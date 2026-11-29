//! D108, U292 and U293 through the run, history provider and analytics transports.
mod support;

use jcompat::jtime::instant_of;
use marathon_analytics::{graphite::*, influx::*, influx2::*};
use marathon_apple::{
    bin::{Tools, xcrun::xcresulttool::Xcresulttool},
    cmd::{CommandResult, remote::ssh::sshj::config::SshLogging, test_support::FakeCommandExecutor},
    listener::{AppleTestRunListener, TestResultsListener, TestResultsListenerConfig},
    logparser::parser::DeviceFailureReason,
};
use marathon_config::{
    vendor::{AppleTimeoutParameters, apple_timeout_configuration},
    *,
};
use marathon_core::{
    analytics::{
        remote::{ExecutionTime, RemoteDataSource, SuccessRate, influx::InfluxQuery},
        *,
    },
    error::*,
    executor::{
        CoreExecutor, SharedDeferred,
        shared::{failure, requested},
    },
    logging::LogSender,
    model::*,
    report::TestEvent,
    runtime::*,
    vendor::{Device, DeviceEvent, DeviceRef, VendorContext},
    wiring::MetricsProvider,
};
use marathon_error::FailureKind;
use marathon_logging::{Component, LogSettings};
use marathon_test_support::{
    factory::{FakeTimer, MarathonFactory},
    stub_device::{StubDevice, StubDeviceOptions},
};
use std::{
    future::pending,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::*;
use tokio::sync::{Notify, oneshot};

const GUARD: Duration = Duration::from_secs(60);
const DATABASES: &str = r#"{"results":[{"series":[{"name":"databases","columns":["name"],"values":[["db"]]}]}]}"#;
const EMPTY: &str = r#"{"results":[{"statement_id":0}]}"#;

fn reply(request: &Request) -> Reply {
    if request.body == "q=SHOW+DATABASES" {
        Reply::ok(DATABASES)
    } else if request.path.starts_with("/api/v2/orgs") {
        Reply::ok(r#"{"orgs":[{"id":"id1","name":"org"}]}"#)
    } else if request.path.starts_with("/api/v2/buckets") {
        Reply::ok(r#"{"buckets":[{"id":"bucket1"}]}"#)
    } else {
        Reply::ok(EMPTY)
    }
}

#[derive(Default)]
struct Capture(Mutex<Vec<TestEvent>>);
impl TrackerInternalAdapter for Capture {
    fn test<'a>(&'a self, event: &'a TestEvent) -> VendorFuture<'a, ()> {
        Box::pin(async move {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        })
    }
}

struct AppleDevice {
    stub: Arc<StubDevice>,
    runtime: Arc<dyn VendorRuntime>,
    logs: LogSender,
    end_at_timeout: bool,
}
impl Device for AppleDevice {
    fn info(&self) -> DeviceInfo {
        self.stub.info()
    }
    fn abi(&self) -> String {
        self.stub.abi()
    }
    fn worker_id(&self) -> Option<String> {
        None
    }
    fn component(&self) -> &Component {
        self.stub.component()
    }
    fn prepare<'a>(&'a self, _: Arc<Configuration>, _: VendorContext) -> VendorFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn execute<'a>(
        &'a self,
        _: Arc<Configuration>,
        _: DevicePoolId,
        batch: BatchRef,
        deferred: Arc<Deferred<TestBatchResults>>,
        context: VendorContext,
    ) -> VendorFuture<'a, ()> {
        Box::pin(async move {
            let mut registry = LogSettings::default();
            let executor = FakeCommandExecutor::new(
                self.runtime.clone(),
                CommandResult {
                    stdout: vec![],
                    stderr: vec![],
                    exit_code: Some(1),
                },
                &mut registry,
            );
            let logging = SshLogging::new(Arc::new(Mutex::new(registry)), Arc::new(|_, _, _, _| {}));
            let reads = AtomicUsize::new(0);
            let timer = Arc::new(FakeTimer(Arc::new(move || {
                match reads.fetch_add(1, Ordering::Relaxed) {
                    0 => ANCHOR - 100,
                    1 => ANCHOR - 50,
                    _ => ANCHOR,
                }
            })));
            let listener = TestResultsListener::new(TestResultsListenerConfig {
                batch: batch.clone(),
                device: self.stub.reference(),
                deferred,
                timer,
                wall: Arc::new(|| ANCHOR),
                logs: self.logs.clone(),
                remote_xcresult: "bundle.xcresult".into(),
                xcresulttool: Arc::new(Xcresulttool::new(Tools {
                    executor: Arc::new(executor),
                    timeouts: Arc::new(apple_timeout_configuration(AppleTimeoutParameters::empty())),
                    runtime: self.runtime.clone(),
                    logging: logging.clone(),
                })),
                xcode_version: None,
                context,
                logging,
                attachment_providers: vec![],
            })?;
            listener.test_run_started().await?;
            listener.test_started(&batch.tests[0]).await?;
            if self.end_at_timeout {
                listener
                    .test_run_failed("Timed out", DeviceFailureReason::Unknown)
                    .await?;
            }
            // Production xcodebuild does not emit test_run_ended on this path (A49).
            listener.after_test_run().await
        })
    }
    fn dispose(&self) -> VendorFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

enum Episode {
    Apple { end_at_timeout: bool },
    DeviceLost,
}

fn attempts(episode: Episode) -> Vec<TestEvent> {
    CoreExecutor::run(move |core| {
        Box::pin(async move {
            let mut factory = MarathonFactory::new();
            let mut sibling = test();
            sibling.method = "unstarted".into();
            factory.tests = vec![test(), sibling];
            let output = factory.configuration.output_dir().join("run");
            let config = &mut factory.configuration.configuration;
            config.output_dir = output;
            config.ignore_failures = false;
            config.uncompleted_test_retry_quota = 0;
            config.batching_strategy = BatchingStrategyConfiguration::FixedSize {
                size: 2,
                duration_millis: None,
                percentile: None,
                time_limit: None,
                last_mile_length: 0,
            };
            let timer = Arc::new(FakeTimer(Arc::new(|| ANCHOR)));
            factory.timer = Some(timer.clone());
            let recorder = Arc::new(Capture::default());
            factory.tracker_probe = Some(recorder.clone());
            let built = factory.build(&core).await?;
            let stub = StubDevice::new(StubDeviceOptions {
                prepare_time_millis: 0,
                test_time_millis: 0,
                crash_with_device_lost_exception: matches!(episode, Episode::DeviceLost),
                ..StubDeviceOptions::default()
            });
            let device = match episode {
                Episode::Apple { end_at_timeout } => DeviceRef(Arc::new(AppleDevice {
                    stub,
                    logs: core.log_queue().sender(),
                    runtime: core.vendor(),
                    end_at_timeout,
                })),
                Episode::DeviceLost => {
                    stub.set_execution_results(
                        factory
                            .tests
                            .into_iter()
                            .map(|t| (t, vec![TestStatus::Passed]))
                            .collect(),
                    );
                    stub.reference()
                }
            };
            assert!(built.provider.send(DeviceEvent::Connected(device)));
            let outcome = tokio::time::timeout(GUARD, built.marathon.run(ExecutionCommand::Run))
                .await
                .expect("run to finish")?;
            assert!(!outcome);
            let captured = std::mem::take(&mut *recorder.0.lock().unwrap());
            assert_eq!(captured.len(), 2);
            assert!(
                captured
                    .iter()
                    .all(|e| e.test_result.status == TestStatus::Failure && e.final_result)
            );
            Ok(captured)
        })
    })
    .unwrap()
}

fn v1_fields(events: Vec<TestEvent>) -> Vec<String> {
    let fields = Arc::new(Mutex::new(Vec::new()));
    let saved = fields.clone();
    run(move |env| {
        Box::pin(async move {
            let peer = Peer::new(reply).await?;
            let client = InfluxClient::connect(&v1(&peer.url), false, env.context, env.io).await?;
            let tracker = InfluxTracker {
                client: client.clone(),
                read_only: false,
            };
            for event in events {
                tracker.track_test(&event).await?;
            }
            client.shutdown().await?;
            *saved.lock().unwrap() = peer
                .shutdown()
                .await?
                .into_iter()
                .filter(|r| r.path.starts_with("/write"))
                .flat_map(|r| r.body.lines().map(fields_of).collect::<Vec<_>>())
                .collect();
            Ok(())
        })
    });
    Arc::into_inner(fields).unwrap().into_inner().unwrap()
}

fn fields_of(line: &str) -> String {
    line.split_ascii_whitespace().nth(1).unwrap().to_owned()
}

#[test]
fn apple_unfinished_and_unstarted_failures_do_not_write_influx_v1_durations_d108() {
    let events = attempts(Episode::Apple { end_at_timeout: false });
    let mut starts: Vec<_> = events.iter().map(|e| e.test_result.start_time).collect();
    starts.sort_unstable();
    assert_eq!(
        (starts, v1_fields(events)),
        (
            vec![ANCHOR - 100, ANCHOR - 50],
            vec!["ignored=0.0,success=0.0".to_owned(); 2]
        )
    );
}

#[test]
fn a_timeout_end_is_measured_but_the_unstarted_sibling_is_not_d108() {
    let events = attempts(Episode::Apple { end_at_timeout: true });
    assert!(events.iter().any(|e| e.test_result.start_time == ANCHOR));
    let mut fields = v1_fields(events);
    fields.sort();
    assert_eq!(
        fields,
        ["duration=50i,ignored=0.0,success=0.0", "ignored=0.0,success=0.0"]
    );
}

#[test]
fn a_returned_batch_does_not_write_one_millisecond_durations_d108() {
    let events = attempts(Episode::DeviceLost);
    assert!(
        events
            .iter()
            .all(|e| e.test_result.end_time - e.test_result.start_time == 1)
    );
    assert_eq!(v1_fields(events), ["ignored=0.0,success=0.0"; 2]);
}

#[derive(Default)]
struct Carbon(Mutex<Vec<String>>);
impl DataSender for Carbon {
    fn send_data<'a>(
        &'a self,
        _: &'a str,
        _: u16,
        data: String,
        _: Arc<dyn CancellationSignal>,
    ) -> ServiceFuture<'a, ()> {
        Box::pin(async move {
            self.0.lock().unwrap().push(data);
            Ok(())
        })
    }
}

#[test]
fn graphite_and_influx_v2_keep_outcomes_without_synthetic_or_invalid_timing_d108() {
    let mut events = attempts(Episode::Apple { end_at_timeout: false });
    events.extend(attempts(Episode::DeviceLost));
    let mut backwards = event(TestStatus::Failure, false);
    Arc::make_mut(&mut backwards.test_result).end_time = 999;
    events.push(backwards);
    let mut zero = event(TestStatus::Passed, false);
    Arc::make_mut(&mut zero.test_result).end_time = 1000;
    events.push(zero);
    for status in [TestStatus::Incomplete, TestStatus::Ignored] {
        let mut invalid = event(status, false);
        Arc::make_mut(&mut invalid.test_result).start_time = 0;
        events.push(invalid);
    }
    run(move |env| {
        Box::pin(async move {
            let peer = Peer::new(reply).await?;
            let client = Influx2Client::connect(&v2(&peer.url), false, env.context.clone()).await?;
            let influx = Influx2Tracker::new(client.clone(), false)?;
            let carbon = Arc::new(Carbon::default());
            let graphite = GraphiteTracker {
                client: BasicGraphiteClient {
                    host: String::new(),
                    port: 2003,
                    prefix: None,
                    sender: carbon.clone(),
                    cancellation: env.context.cancellation,
                },
                read_only: false,
            };
            for event in events {
                influx.track_test(&event).await?;
                graphite.track_test(&event).await?;
            }
            client.shutdown().await?;
            let fields: Vec<_> = peer
                .shutdown()
                .await?
                .into_iter()
                .filter(|r| r.path.starts_with("/api/v2/write"))
                .map(|r| fields_of(&r.body))
                .collect();
            assert_eq!(
                fields,
                [
                    "ignored=0.0,success=0.0",
                    "ignored=0.0,success=0.0",
                    "ignored=0.0,success=0.0",
                    "ignored=0.0,success=0.0",
                    "ignored=0.0,success=0.0",
                    "duration=0.0,ignored=0.0,success=1.0",
                    "ignored=0.0",
                    "ignored=1.0,success=1.0",
                ]
            );
            let data = carbon.0.lock().unwrap();
            assert_eq!(data.len(), 6);
            for failure in &data[..5] {
                assert!(failure.lines().any(|line| line.contains(".success 0 ")));
                assert!(failure.lines().any(|line| line.contains(".ignored 0 ")));
                assert_eq!(failure.lines().count(), 2);
            }
            assert!(data[5].lines().any(|line| line.contains(".duration 0 ")));
            Ok(())
        })
    });
}

#[test]
fn run_local_observations_ignore_bad_samples_but_keep_a_measured_zero_d108() {
    let mut results: Vec<_> = attempts(Episode::DeviceLost)
        .into_iter()
        .map(|e| (*e.test_result).clone())
        .collect();
    let mut no_start = (*event(TestStatus::Failure, false).test_result).clone();
    no_start.start_time = 0;
    results.push(no_start);
    run(move |env| {
        Box::pin(async move {
            let peer = Peer::new(reply).await?;
            let mut config = v1(&peer.url);
            config.defaults.observed_duration_min_tests = Some(1);
            let provider = MetricsProviderFactory::new(env.context.clone(), Arc::new(env.clients()))?
                .create_for(&AnalyticsConfiguration::InfluxDb(config), false)
                .await?;
            let limit = instant_of(0, 0).unwrap();
            provider.observe_execution_times(&results).await?;
            assert_eq!(provider.execution_time(&test(), 80.0, limit).await?, 300_000.0);
            let mut measured = (*event(TestStatus::Passed, false).test_result).clone();
            measured.end_time = measured.start_time;
            provider.observe_execution_times(&[measured]).await?;
            assert_eq!(provider.execution_time(&test(), 80.0, limit).await?, 0.0);
            provider.close().await?;
            peer.shutdown().await?;
            Ok(())
        })
    });
}

#[test]
fn a_top_level_influx_v1_error_keeps_its_message_u292() {
    let result = marathon_analytics::influx::decode(r#"{"error":"database not found: x"}"#).unwrap();
    assert_eq!(result.error.as_deref(), Some("database not found: x"));
    assert!(result.results.is_empty());
}

#[test]
fn invalid_influx_v1_envelopes_retry_and_are_unavailable_but_valid_empty_is_not_u292() {
    run(|env| {
        Box::pin(async move {
            for (body, valid) in [
                ("{}", false),
                (r#"{"results":null}"#, false),
                (r#"{"results":{}}"#, false),
                ("not JSON", false),
                (EMPTY, true),
                (r#"{"results":[{"statement_id":0,"series":[]}]}"#, true),
                (r#"{"results":[]}"#, true),
            ] {
                let mut queries = 0;
                let peer = Peer::new(move |r| {
                    if r.method != "GET" {
                        return reply(r);
                    }
                    queries += 1;
                    if queries > 3 { Reply::dropped() } else { Reply::ok(body) }
                })
                .await?;
                let clock = RefreshGate::new(env.context.clock.clone());
                let context = MetricsContext {
                    clock: clock.clone(),
                    ..env.context.clone()
                };
                let provider = MetricsProviderFactory::new(context, Arc::new(env.clients()))?
                    .create_for(&AnalyticsConfiguration::InfluxDb(v1(&peer.url)), false)
                    .await?;
                let limit = instant_of(0, 0).unwrap();
                assert_eq!(provider.success_rate(&test(), limit).await?, 0.0);
                assert_eq!(
                    provider.lookup().success_rate_available(limit, "the test"),
                    valid,
                    "{body}"
                );
                if !valid {
                    clock.entered.notified().await;
                    assert_eq!(peer.requests.lock().unwrap().len(), 4);
                    clock.release.notify_one();
                    peer.wait_requests(5).await;
                }
                provider.close().await?;
                let queries = peer.shutdown().await?.iter().filter(|r| r.method == "GET").count();
                assert_eq!(queries, if valid { 1 } else { 4 }, "{body}");
            }
            Ok(())
        })
    });
}

struct RefreshGate {
    clock: Arc<dyn VendorClock>,
    entered: Notify,
    release: Notify,
}
impl RefreshGate {
    fn new(clock: Arc<dyn VendorClock>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            entered: Notify::new(),
            release: Notify::new(),
        })
    }
}
impl VendorClock for RefreshGate {
    fn delay(&self, millis: i64, cancellation: Arc<dyn CancellationSignal>) -> VendorFuture<'_, ()> {
        if millis != 5_000 {
            return self.clock.delay(millis, cancellation);
        }
        Box::pin(async move {
            self.entered.notify_one();
            tokio::select! {
                reason = cancellation.cancelled() => Err(VendorError::Cancelled(reason)),
                _ = self.release.notified() => Ok(()),
            }
        })
    }
    fn with_timeout<'a>(
        &'a self,
        parent: Arc<dyn CancellationSignal>,
        millis: i64,
        body: VendorTimeoutBody<'a>,
    ) -> VendorFuture<'a, ()> {
        self.clock.with_timeout(parent, millis, body)
    }
    fn with_timeout_or_null<'a>(
        &'a self,
        parent: Arc<dyn CancellationSignal>,
        millis: i64,
        body: VendorTimeoutBody<'a>,
    ) -> VendorFuture<'a, Option<()>> {
        self.clock.with_timeout_or_null(parent, millis, body)
    }
}

#[test]
fn cancellation_of_inflight_influx_query_does_not_block_client_shutdown_u293() {
    run(|env| {
        Box::pin(async move {
            let (release, held) = oneshot::channel();
            let mut held = Some(held);
            let peer = Peer::with_async_replies(move |r| {
                let gate = (r.method == "GET").then(|| held.take().unwrap());
                let response = reply(r);
                async move {
                    if let Some(gate) = gate {
                        let _ = gate.await;
                        return Reply::dropped();
                    }
                    response
                }
            })
            .await?;
            let client = InfluxClient::connect(&v1(&peer.url), false, env.context, env.io).await?;
            let reader = client.clone();
            let query = tokio::spawn(async move { reader.query("SELECT 1", "db").await });
            peer.wait_requests(2).await;
            client.shutdown().await?;
            assert!(matches!(query.await.unwrap(), Err(OperationError::Cancelled(_))));
            release.send(()).unwrap();
            peer.shutdown().await?;
            Ok(())
        })
    });
}

#[derive(Default)]
struct HeldHistory {
    entered: Notify,
    dropped: Notify,
    initial_failures: AtomicUsize,
    closed: AtomicUsize,
}
struct NotifyDrop<'a>(&'a Notify);
impl Drop for NotifyDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}
impl HeldHistory {
    async fn query<T>(&self) -> OperationResult<T> {
        if self
            .initial_failures
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(failure(FailureKind::Io, "history is unavailable").into());
        }
        let _ending = NotifyDrop(&self.dropped);
        self.entered.notify_one();
        pending().await
    }
}
impl RemoteDataSource for HeldHistory {
    fn request_all_success_rates(&self, _: jcompat::jtime::Instant) -> ServiceFuture<'_, Vec<SuccessRate>> {
        Box::pin(self.query())
    }
    fn request_all_execution_times(&self, _: f64, _: jcompat::jtime::Instant) -> ServiceFuture<'_, Vec<ExecutionTime>> {
        Box::pin(self.query())
    }
    fn close(&self) -> ServiceFuture<'_, ()> {
        Box::pin(async {
            self.closed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    }
}

#[test]
fn cancellation_of_background_history_when_parse_ends_does_not_close_the_source_u293() {
    CoreExecutor::run(|core| {
        Box::pin(async move {
            let history = Arc::new(HeldHistory {
                initial_failures: AtomicUsize::new(3),
                ..HeldHistory::default()
            });
            let mut factory = MarathonFactory::new();
            factory.tests = vec![test()];
            let limit = instant_of(0, 0).unwrap();
            factory.configuration.configuration.flakiness_strategy = FlakinessStrategyConfiguration::Probability {
                min_success_rate: 0.95,
                max_count: 3,
                time_limit: limit,
            };
            let clock = RefreshGate::new(core.vendor_clock());
            let (source, gate) = (history.clone(), clock.clone());
            factory.analytics = Some(Box::new(move |mut context| {
                context.clock = gate;
                Ok(Analytics::new(MetricsProviderImpl::new(source, defaults(), context)?))
            }));
            let built = factory.build(&core).await?;
            let marathon = built.marathon;
            tokio::time::timeout(GUARD, async {
                marathon.dependencies().analytics.success_rate(&test(), limit).await?;
                clock.entered.notified().await;
                clock.release.notify_one();
                history.entered.notified().await;
                let parse = || ExecutionCommand::Parse {
                    output_file_name: None,
                    include_flaky_tests: true,
                };
                assert!(marathon.run(parse()).await?);
                assert_eq!(
                    history.closed.load(Ordering::Relaxed),
                    0,
                    "C26 keeps the history client open"
                );
                history.dropped.notified().await;
                assert!(marathon.run(parse()).await?);
                Ok(())
            })
            .await
            .expect("successful parse must stop the stalled refresh")
        })
    })
    .unwrap();
}

fn cancel_run(probability: bool, signal: Option<i32>) {
    CoreExecutor::run(move |core| {
        Box::pin(async move {
            let history = Arc::new(HeldHistory::default());
            let source = history.clone();
            let mut factory = MarathonFactory::new();
            factory.tests = vec![test()];
            let output = factory.configuration.output_dir().join("run");
            let config = &mut factory.configuration.configuration;
            config.output_dir = output;
            config.ignore_failures = false;
            let limit = instant_of(0, 0).unwrap();
            if probability {
                config.flakiness_strategy = FlakinessStrategyConfiguration::Probability {
                    min_success_rate: 0.95,
                    max_count: 3,
                    time_limit: limit,
                };
            } else {
                config.sorting_strategy = SortingStrategyConfiguration::ExecutionTime {
                    percentile: 80.0,
                    time_limit: limit,
                };
            }
            let (read_context, wired) = oneshot::channel();
            factory.analytics = Some(Box::new(move |context| {
                assert!(read_context.send(context.cancellation.clone()).is_ok());
                Ok(Analytics::new(MetricsProviderImpl::new(source, defaults(), context)?))
            }));
            let trigger = Arc::new(SharedDeferred::default());
            let exit = Arc::new(Mutex::new(None));
            let exited = Arc::new(Notify::new());
            if signal.is_some() {
                factory.signal_trigger = Some(trigger.clone());
                let (exit, exited) = (exit.clone(), exited.clone());
                factory.exit = Some(Arc::new(move |status| {
                    *exit.lock().unwrap() = Some(status);
                    exited.notify_one();
                }));
            }
            let built = factory.build(&core).await?;
            let owner = core.job(JobKind::Ordinary, None);
            let run_owner = owner.clone();
            let run = core.spawn(
                core.job(JobKind::Ordinary, None),
                Box::new(move |_| {
                    Box::pin(async move {
                        assert!(!built.marathon.run_under(ExecutionCommand::Run, Some(run_owner)).await?);
                        Ok(())
                    })
                }),
            );
            tokio::time::timeout(GUARD, async {
                history.entered.notified().await;
                if let Some(number) = signal {
                    trigger.complete(Ok(number));
                    history.dropped.notified().await;
                    exited.notified().await;
                    assert_eq!(*exit.lock().unwrap(), Some(128 + number));
                    // A real exit would end the process. Release the manual relay's final wait.
                    owner.cancel(requested("test exit"));
                } else {
                    owner.cancel(requested("stop test run"));
                    history.dropped.notified().await;
                }
                run.join().await
            })
            .await
            .expect("cancellation while the history source is still blocked")?;
            assert!(
                wired.await.unwrap().reason().is_some(),
                "run shutdown must cancel the history context"
            );
            Ok(())
        })
    })
    .unwrap();
}

#[test]
fn cancellation_by_owner_interrupts_shard_history_u293() {
    cancel_run(true, None);
}

#[test]
fn cancellation_by_owner_interrupts_coverage_history_u293() {
    cancel_run(false, None);
}

#[test]
fn cancellation_by_sigint_interrupts_shard_history_u293() {
    cancel_run(true, Some(2));
}

#[test]
fn cancellation_by_sigterm_interrupts_coverage_history_u293() {
    cancel_run(false, Some(15));
}
