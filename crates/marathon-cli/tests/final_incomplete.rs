//! D109 and U294 through CLI binding, the real scheduler and the stdout subscriber.
use marathon_cli::{
    application::{CliOutput, CliRunner, Console, MarathonRun, Process},
    core_output::RunConsoleSink,
    run_cli,
};
use marathon_config::{Configuration, VendorConfiguration};
use marathon_core::{
    error::{Failure, OperationError},
    executor::{CoreExecutor, SharedDeferred},
    model::ExecutionCommand,
    runtime::JobKind,
    time::ReplayDriver,
    vendor::DeviceEvent,
};
use marathon_logging::{LogSettings, OutputTarget, Vendor};
use marathon_test_support::{
    factory::MarathonFactory,
    scenario,
    stub_device::{StubDevice, StubDeviceOptions},
};
use serde_json::json;
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);
impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("buffer poisoned"))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Runner {
    first_incomplete: bool,
}
struct Run {
    factory: MarathonFactory,
    first_incomplete: bool,
}
impl CliRunner for Runner {
    fn construct(
        &self,
        configuration: Arc<Configuration>,
        logging: Arc<Mutex<LogSettings>>,
        console: Arc<Console>,
    ) -> Result<Box<dyn MarathonRun>, Failure> {
        assert!(!configuration.debug);
        logging.lock().unwrap().configure(configuration.debug, Vendor::Android);
        let mut factory = MarathonFactory::new();
        factory.configuration.configuration = (*configuration).clone();
        factory.configuration.configuration.vendor_configuration = VendorConfiguration::Stub;
        factory.tests = vec![scenario::test("pkg", "Copies", "test")];
        factory.logging = logging.clone();
        factory.console_sink = Some(Arc::new(RunConsoleSink::new(console, logging, Box::new(|_| 0))));
        Ok(Box::new(Run {
            factory,
            first_incomplete: self.first_incomplete,
        }))
    }
}
fn scripted(serial: &str) -> Arc<StubDevice> {
    StubDevice::new(StubDeviceOptions {
        serial_number: serial.into(),
        scripted: true,
        ..StubDeviceOptions::default()
    })
}
fn finish(device: &StubDevice, status: &str) {
    assert_eq!(
        device.deliver(&json!({"event":"batch-result", "results":[
            {"test":"pkg.Copies#test", "status":status, "start":1, "end":2}
        ]})),
        None
    );
}
impl MarathonRun for Run {
    fn run(self: Box<Self>, command: ExecutionCommand) -> Result<bool, Failure> {
        let Run {
            mut factory,
            first_incomplete,
        } = *self;
        let _factory_output = factory.configuration.output.take();
        CoreExecutor::run_virtual_with_watchdog(Duration::from_secs(60), move |core, driver| {
            Box::pin(async move {
                let built = factory.build(&core).await?;
                let root = core.job(JobKind::Ordinary, None);
                let context = core.context(root);
                let subscribed = SharedDeferred::new();
                let ack = subscribed.clone();
                *built.provider.on_subscribe.lock().unwrap() = Some(Arc::new(move || {
                    ack.complete(Ok(()));
                }));
                let mut running = Box::pin(built.marathon.run_async(&command, &context));
                while subscribed.completed().is_none() {
                    assert!(futures_util::poll!(running.as_mut()).is_pending());
                    driver.drain_current().await.unwrap();
                }
                let a = scripted("first");
                let b = scripted("second");
                for device in [&a, &b] {
                    assert!(built.provider.send(DeviceEvent::Connected(device.reference())));
                    driver.drain_current().await.unwrap();
                    assert_eq!(device.deliver(&json!({"event":"prepare-done"})), None);
                    driver.drain_current().await.unwrap();
                }
                driver.advance_to(100).await.unwrap();
                if first_incomplete {
                    finish(&a, "INCOMPLETE");
                    driver.drain_current().await.unwrap();
                    assert!(
                        futures_util::poll!(running.as_mut()).is_pending(),
                        "copy B must have a say"
                    );
                    finish(&b, "PASSED");
                } else {
                    finish(&a, "PASSED");
                }
                driver.drain_current().await.unwrap();
                let verdict = running
                    .await
                    .map_err(|error| OperationError::Failed(error.failure().clone()))?;
                Ok(verdict)
            })
        })
        .map_err(|error| match error {
            OperationError::Failed(cause) => cause,
            OperationError::Cancelled(reason) => reason.failure().clone(),
        })
    }
}

fn cli(first_incomplete: bool) -> Result<String, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join("Marathonfile"),
        "name: copies
outputDir: out
debug: false
uncompletedTestRetryQuota: 0
flakinessStrategy:
  type: fixed
  count: 1
executionStrategy:
  mode: ANY_SUCCESS
  fast: true
vendorConfiguration:
  type: Android
  applicationApk: app.apk
",
    )?;
    let stdout = Buffer::default();
    let stderr = Buffer::default();
    let output = CliOutput::new(
        Box::new(stdout.clone()),
        Box::new(stderr.clone()),
        OutputTarget::Pipe,
        Box::new(|_| "00:00:00.000".into()),
    )?;
    let status = run_cli(
        &[],
        &Process {
            cwd: dir.path().into(),
            environment: vec![("ANDROID_HOME".into(), "/android-sdk".into())],
            now: jcompat::jtime::instant_of(0, 0).ok_or("representable epoch")?,
        },
        &Runner { first_incomplete },
        &output,
    );
    let text = String::from_utf8(stdout.0.lock().unwrap().clone())?;
    assert_eq!(
        status,
        0,
        "{text}\n{:?}",
        String::from_utf8_lossy(&stderr.0.lock().unwrap())
    );
    assert!(text.contains("Marathon execution finished\n"), "{text}");
    Ok(text)
}

#[test]
fn a_pass_after_a_final_incomplete_exits_zero_d109() -> Result<(), Box<dyn std::error::Error>> {
    let text = cli(true)?;
    assert!(text.contains("1 passed, 0 failed, 0 ignored tests"), "{text}");
    Ok(())
}

#[test]
fn both_redundant_batch_lines_reach_the_cli_with_debug_off_u294() -> Result<(), Box<dyn std::error::Error>> {
    let text = cli(false)?;
    assert!(
        text.contains(
            "INFO marathon_core::pool_decision: Stopping redundant batch on second in pool omni: pkg.Copies#test"
        ),
        "{text}"
    );
    assert!(
        text.contains("INFO marathon_core::pool_decision: Pool omni stopped 1 redundant batches"),
        "{text}"
    );
    assert!(!text.contains("DEBUG marathon_core"), "{text}");
    Ok(())
}
