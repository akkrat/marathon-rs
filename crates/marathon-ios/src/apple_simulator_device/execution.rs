//! Port of vendor/vendor-apple/ios/src/main/kotlin/com/malinskiy/marathon/apple/ios/AppleSimulatorDevice.kt

use super::*;
use marathon_apple::{
    apple_device_test_runner::{AppleDeviceTestRunner, RunError},
    cmd::{
        SealCause, ShutdownWindow, Termination, TransferCleanup, failure,
        remote::ssh::sshj::error::{CONNECTION_EXCEPTION, ILLEGAL_STATE_EXCEPTION, TRANSPORT_EXCEPTION, is_instance},
        retained_tasks::panic_as_error,
    },
    device::batch_failure_policy::BatchLoss,
};
use marathon_config::vendor::{GrantLifecycle, LifecycleAction};
use marathon_core::executor::shared::Signal;
use marathon_error::FailureKind;

/// The line listeners a batch has installed, removed when it is dropped.
struct InstalledLines<'a> {
    device: &'a AppleSimulatorDevice,
    lines: Vec<Arc<dyn LineListener>>,
}
impl Drop for InstalledLines<'_> {
    fn drop(&mut self) {
        for line in std::mem::take(&mut self.lines) {
            let _ = self.device.remove_line_listener(&line);
        }
    }
}

/// D93: a sealed simulator's one window, with its verdict, and the receipt it is decided on: what the simulator ran when
/// it was sealed. Sealed, it starts nothing new.
pub(super) struct Shutdown {
    window: Arc<ShutdownWindow>,
    /// A run-stopped device can use the D93 lifecycle floor during provider teardown.
    by_run_stop: bool,
    /// D93 (round 7): why it was sealed, which alone classifies a refusal after it.
    pub(super) cause: SealCause,
    batches: Vec<Arc<BatchJob>>,
    preparations: Vec<Arc<prepare::PreparationJob>>,
    transfers: Vec<Arc<marathon_apple::cmd::TransferReceipt>>,
    discarded_pull: Option<Arc<marathon_apple::cmd::TransferReceipt>>,
    /// The xcodebuild sessions registered and not confirmed to have ended when it was sealed: one still running (a
    /// batch's, a parse's) and one whose exec or close could not be confirmed. No session registers after the seal.
    sessions: Vec<Arc<marathon_apple::xcodebuild_session::XcodebuildSession>>,
    recordings: Vec<Arc<super::recording::Recording>>,
}
pub(super) struct BatchJob {
    batch: BatchRef,
    signal: Arc<Signal>,
    done: Arc<SharedDeferred<()>>,
    outcome: Mutex<Option<Result<(), RunError>>>,
}
impl AppleSimulatorDevice {
    pub(super) async fn execute_batch(
        &self,
        configuration: Arc<Configuration>,
        pool: DevicePoolId,
        batch: BatchRef,
        result: Arc<Deferred<TestBatchResults>>,
        context: VendorContext,
    ) -> VendorResult<()> {
        let outcome = self
            .execute_registered(configuration, pool, batch, result, &context)
            .await;
        // Kotlin finally runs even for disposal's rejection, before an unstarted batch runs.
        let finished = self
            .services
            .monotonic
            .nanos("ios.AppleSimulatorDevice.nanoTime")
            .map_err(clock_error)?;
        self.state().previous_batch_finished_at = Some(finished);
        outcome
    }
    async fn execute_registered(
        &self,
        configuration: Arc<Configuration>,
        pool: DevicePoolId,
        batch: BatchRef,
        result: Arc<Deferred<TestBatchResults>>,
        context: &VendorContext,
    ) -> VendorResult<()> {
        let job = Arc::new(BatchJob {
            batch: batch.clone(),
            signal: Signal::new(),
            done: SharedDeferred::new(),
            outcome: Mutex::new(None),
        });
        let rejected = {
            let mut state = self.state();
            let refusal = state.refusal_error(&self.serial);
            if refusal.is_none() {
                state.running = Some(job.clone());
            }
            refusal
        };
        if let Some(refusal) = rejected {
            return Err(refusal);
        }
        let device = self.this()?;
        let running = job.clone();
        let ctx = VendorContext {
            cancellation: job.signal.clone(),
            ..context.clone()
        };
        let output = result.clone();
        let batch_id = batch.id.clone();
        let caller_cancellation = context.cancellation.clone();
        self.retained.spawn(self.services.runtime.as_ref(), async move {
            // D84: a panic is this batch's error too, so that the caller and disposal hear of its end.
            let outcome = match panic_as_error(async {
                Ok(
                    marathon_apple::cmd::device_commands::as_registered_batch(device.run_batch(
                        configuration,
                        pool,
                        batch,
                        output,
                        &ctx,
                        caller_cancellation,
                    ))
                    .await,
                )
            })
            .await
            {
                Ok(outcome) => outcome,
                Err(panic) => Err(RunError::from(panic)),
            };
            let completion = outcome.clone().map_err(RunError::into_vendor);
            *running.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
            {
                let mut state = device.state();
                if state
                    .running
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &running))
                {
                    state.running = None;
                }
            }
            running.done.complete(completion);
            Ok(())
        });
        let awaited = job.done.wait_in(context.cancellation.clone()).await.map(|_| ());
        let outcome = match awaited {
            Ok(()) => Ok(()),
            Err(error) => {
                let recorded = job.outcome.lock().unwrap_or_else(|e| e.into_inner()).clone();
                match recorded {
                    Some(Err(original)) if original.clone().into_vendor() == error => Err(original),
                    _ => Err(RunError::from(error)),
                }
            }
        };
        self.classify(outcome, &job, &batch_id, &result, context).await
    }
    async fn run_batch(
        &self,
        configuration: Arc<Configuration>,
        pool: DevicePoolId,
        batch: BatchRef,
        result: Arc<Deferred<TestBatchResults>>,
        context: &VendorContext,
        caller_cancellation: Arc<dyn marathon_core::runtime::CancellationSignal>,
    ) -> Result<(), RunError> {
        if let Some(reason) = context.cancellation.reason() {
            return Err(VendorError::Cancelled(reason).into());
        }
        let previous = self.state().previous_batch_finished_at;
        if let Some(previous) = previous
            && self.services.logging.enabled(&self.logger, Level::DEBUG)
        {
            let now = self
                .services
                .monotonic
                .nanos("ios.AppleSimulatorDevice.nanoTime")
                .map_err(clock_error)?;
            self.log(
                Level::DEBUG,
                format!(
                    "Device {} idle gap before batch {}: {} ms",
                    self.serial,
                    batch.id.to_owned(),
                    now.wrapping_sub(previous) / 1_000_000
                ),
                None,
            );
        }
        let (listeners, lines) =
            self.create_execution_listeners(pool, batch.clone(), result.clone(), context.clone())?;
        // D84: removed however the batch ends, an unwind included, so that the next batch does not inherit them.
        let mut installed = InstalledLines {
            device: self,
            lines: Vec::new(),
        };
        for line in &lines {
            self.add_line_listener(line.clone())?;
            installed.lines.push(line.clone());
        }
        let outcome = async {
            let bundle = self.state().bundle.clone().ok_or_else(|| {
                VendorError::Other(failure(
                    FailureKind::UninitializedProperty,
                    "lateinit property testBundle has not been initialized",
                ))
            })?;
            if self.services.vendor.permissions.lifecycle == GrantLifecycle::BeforeEachBatch {
                for permission in &self.services.vendor.permissions.grant {
                    self.grant(*permission, bundle.app_id(), context).await?;
                }
            }
            if let Some(reason) = context.cancellation.reason() {
                return Err(VendorError::Cancelled(reason).into());
            }
            let mut runner = AppleDeviceTestRunner::new(
                self.this()?,
                self.services.runtime.clone(),
                self.services.logging.clone(),
            );
            runner.observe_batch_results(result, caller_cancellation);
            runner.session_close_timeout =
                marathon_apple::bin::java_duration_of_millis(self.services.timeouts.session_close_millis);
            runner
                .execute(&configuration, &bundle, &batch, &listeners, context)
                .await
        }
        .await;
        for line in std::mem::take(&mut installed.lines) {
            self.remove_line_listener(&line)?;
        }
        outcome
    }
    async fn classify(
        &self,
        outcome: Result<(), RunError>,
        job: &Arc<BatchJob>,
        batch: &str,
        results: &Arc<Deferred<TestBatchResults>>,
        context: &VendorContext,
    ) -> VendorResult<()> {
        // A timeout or transport outcome can race the seal. Once the pool has stopped
        // the batch, cleanup still needs its receipt, but this is not a device failure.
        if self.pool_stopped() {
            self.join_cancelled(job, context).await?;
            return Err(VendorError::Cancelled(marathon_core::executor::shared::requested(
                "All tests in the pool are decided",
            )));
        }
        let completed = results.completed();
        let progress = completed
            .as_ref()
            .is_some_and(|r| r.as_ref().is_ok_and(|r| !r.finished.is_empty() || !r.failed.is_empty()));
        let error = match outcome {
            Ok(()) => {
                let loss = self.state().policy.on_batch_completed(progress);
                if let Some(loss) = loss {
                    self.mark_lost();
                    return Err(loss.into_vendor());
                }
                return Ok(());
            }
            Err(error) => error,
        };
        if matches!(error.error, VendorError::DeviceLost(_)) {
            self.retire();
            return Err(error.into_vendor());
        }
        if error.error.failure().kind == FailureKind::Timeout {
            let error = error.into_vendor();
            let loss = self
                .state()
                .policy
                .on_batch_timed_out(error.failure().clone(), progress);
            if let Some(loss) = loss {
                self.mark_lost();
                return Err(loss.into_vendor());
            }
            return Err(error);
        }
        if matches!(error.error, VendorError::Cancelled(_)) {
            self.join_cancelled(job, context).await?;
            // D93 (round 7): on a sealed simulator only the seal's cause says what the cancelled batch is.
            let cause = self.state().shutdown.as_ref().map(|s| s.cause);
            // A disposal outside a stop keeps the existing rule for a cancelled call: its caller's own cancel came first.
            if matches!(cause, Some(SealCause::RunStop | SealCause::PoolStop)) {
                return Err(error.into_vendor());
            }
            if context.cancellation.reason().is_none() {
                return Err(BatchLoss::new(error.into_vendor().failure().clone()).into_vendor());
            }
            return Err(error.into_vendor());
        }
        let class = error.error.failure().kind.to_owned();
        if [CONNECTION_EXCEPTION, TRANSPORT_EXCEPTION, ILLEGAL_STATE_EXCEPTION]
            .iter()
            .any(|base| is_instance(&class, base.clone()))
        {
            self.mark_lost();
            return Err(BatchLoss::new(error.into_vendor().failure().clone()).into_vendor());
        }
        if let Some(reason) = error.reason {
            let results = completed.transpose()?;
            let passed = results.as_ref().is_some_and(|r| !r.finished.is_empty());
            let loss = self.state().policy.on_batch_failed(
                reason,
                error.clone().into_vendor().failure().clone(),
                passed,
                progress,
            );
            if let Some(loss) = loss {
                if listeners::not_fixed_by_setup(reason) {
                    self.retire();
                } else {
                    self.mark_lost();
                }
                return Err(loss.into_vendor());
            }
            if results.is_none() {
                return Err(VendorError::BatchExecution(failure(
                    FailureKind::BatchExecution,
                    error
                        .error
                        .failure()
                        .message
                        .to_owned()
                        .unwrap_or_else(|| reason.name().into()),
                )));
            }
            self.log(
                Level::WARN,
                format!(
                    "Test batch {} failed on {}, keeping the device",
                    batch.to_owned(),
                    self.serial
                ),
                Some(error.into_vendor().failure().clone()),
            );
            return Ok(());
        }
        Err(error.into_vendor())
    }
    /// A batch whose call was cancelled. D93: once the simulator is sealed this is part of its one window, and what did
    /// not end in it is for its disposal to report; otherwise the call has its own window, as in Kotlin.
    async fn join_cancelled(&self, job: &Arc<BatchJob>, context: &VendorContext) -> VendorResult<()> {
        let sealed = self.state().shutdown.clone();
        if let Some(shutdown) = sealed {
            if let Termination::Unconfirmed(_) = self.finish_work().await {
                self.retire();
            }
            // An error while deciding is this call's error too, as the window's wait's was before D93.
            return match shutdown.window.failure() {
                Some(error) => Err(error),
                None => Ok(()),
            };
        }
        self.stop_and_join(Some(job.clone()), Vec::new(), Vec::new(), context)
            .await
    }
    /// D93: seals the simulator, once: from now on it starts no batch, preparation or send, its window for ending what it
    /// runs (`cancelled_batch_millis`) starts, and what it runs now is the receipt its one verdict is decided on. No I/O,
    /// no blocking: the run's stop calls it on the core thread.
    pub(super) fn seal(&self) -> Arc<Shutdown> {
        let mut state = self.state();
        self.seal_locked(&mut state, SealCause::RunStop, None)
    }
    pub(crate) fn signal_seal(&self, finish: marathon_core::signal_finish::SignalFinish) {
        self.signal_finish.set(finish);
        self.commands.limit_commands_for_signal(finish);
        let mut state = self.state();
        state.pulls.limit_for_signal(finish);
        let shutdown = self.seal_locked(&mut state, SealCause::RunStop, None);
        self.stop_all(&shutdown);
    }
    /// D93 (round 8): the provider's termination at the run's end, just before it disposes of the simulator: a refusal after
    /// it is an orderly cancellation; the disposal keeps its own limits (not a run's stop).
    pub(crate) fn seal_for_termination(&self, deadline: i64) {
        let mut state = self.state();
        state.provider_deadline = Some(deadline);
        self.seal_locked(&mut state, SealCause::Termination, Some(deadline));
    }
    pub(crate) fn limit_pulls_for_signal(&self, finish: marathon_core::signal_finish::SignalFinish) {
        self.signal_finish.set(finish);
        self.commands.limit_commands_for_signal(finish);
        self.state().pulls.limit_for_signal(finish);
    }
    pub(crate) fn limit_pulls_for_provider_shutdown(&self, deadline: i64) {
        self.state().pulls.limit_to(deadline);
    }
    pub(crate) fn quarantine_after_provider_timeout(&self, deadline: i64) -> bool {
        let mut state = self.state();
        state.pulls.limit_to(deadline);
        if let Some(shutdown) = &state.shutdown {
            shutdown.window.decide(Termination::Unconfirmed(vec![
                "provider work on it did not stop".to_owned(),
            ]));
        }
        drop(state);
        self.mark_quarantined("provider work on it did not stop")
    }
    /// The run's stop: its window also bounds the on-dispose lifecycle and the lease's release (D93's 75 s).
    pub(super) fn seal_for_run_stop(&self) {
        let mut state = self.state();
        let shutdown = self.seal_locked(&mut state, SealCause::RunStop, None);
        if self.signal_finish.current().is_none() {
            state.pulls.limit_to(shutdown.window.deadline);
        }
    }
    pub(super) fn seal_for_decided_pool(&self, batch: Option<&BatchRef>) {
        let mut state = self.state();
        if state.discarded_batch.is_some() {
            return;
        }
        state.discarded_batch = batch
            .cloned()
            .or_else(|| state.running.as_ref().map(|job| job.batch.clone()));
        let discarded = state.discarded_batch.as_ref().map(|batch| {
            let source = self.remote.remote_xcresult_file(batch);
            (batch.id.clone(), source)
        });
        let shutdown = self.seal_locked(&mut state, SealCause::PoolStop, None);
        // An earlier seal keeps its own receipt, but does not undo the pool's discard.
        if let Some((_, source)) = &discarded
            && shutdown.cause != SealCause::PoolStop
            && let Some(pull) = state.bundle_pulls.get(source).and_then(std::sync::Weak::upgrade)
        {
            pull.stop(
                marathon_apple::cmd::cancelled("Redundant batch stopped"),
                Some(shutdown.window.deadline),
            );
        }
        drop(state);
        if let Some((id, source)) = discarded {
            self.services.artifacts.release(&self.serial, &source);
            self.log(
                Level::DEBUG,
                format!("Discarding xcresult bundle for stopped batch {id}"),
                None,
            );
        }
    }
    pub(super) fn pool_stopped(&self) -> bool {
        self.state()
            .shutdown
            .as_ref()
            .is_some_and(|s| s.cause == SealCause::PoolStop)
    }
    /// D93 (round 7): records the seal with its cause, closes the device's command gate in the same critical section, and
    /// stops at once what the device registered before it (`stop_all`): nothing registered before the seal starts after it.
    fn seal_locked(&self, state: &mut State, cause: SealCause, provider_deadline: Option<i64>) -> Arc<Shutdown> {
        if let Some(shutdown) = &state.shutdown {
            return shutdown.clone();
        }
        let deadline = self
            .services
            .context
            .clock
            .now_millis()
            .saturating_add(self.services.timeouts.cancelled_batch_millis.max(0));
        let shutdown = Arc::new(Shutdown {
            window: ShutdownWindow::new(deadline.min(provider_deadline.unwrap_or(i64::MAX))),
            by_run_stop: cause == SealCause::RunStop,
            cause,
            batches: state.running.clone().into_iter().collect(),
            preparations: state.preparations.clone(),
            // D91: a send whose cleanup was not confirmed earlier in the run counts too (`send_stop` keeps those).
            transfers: state
                .transfers
                .iter()
                .filter(|t| t.ended() != Some(TransferCleanup::Confirmed))
                .cloned()
                .collect(),
            // Earlier, reported bundles stay on the provider's artifact budget.
            discarded_pull: state
                .discarded_batch
                .as_ref()
                .filter(|_| cause == SealCause::PoolStop)
                .and_then(|batch| state.bundle_pulls.get(&self.remote.remote_xcresult_file(batch)))
                .and_then(std::sync::Weak::upgrade),
            sessions: state
                .sessions
                .iter()
                .filter(|s| s.ended() != Some(true))
                .cloned()
                .collect(),
            recordings: state.recordings.iter().filter(|r| r.needs_stop()).cloned().collect(),
        });
        state.shutdown = Some(shutdown.clone());
        let why = state.refusal(&self.serial).unwrap_or_default();
        self.commands.seal(cause, failure(FailureKind::IllegalState, why));
        self.stop_all(&shutdown);
        match self.me.upgrade() {
            Some(device) => {
                let deciding = shutdown.clone();
                self.retained.spawn(self.services.runtime.as_ref(), async move {
                    device.decide(deciding).await;
                    Ok(())
                });
            }
            None => {
                shutdown.window.decide(Termination::Unconfirmed(vec![
                    "the simulator's allocation was released".into(),
                ]));
            }
        }
        shutdown
    }
    /// D93: the one decision on the sealed simulator's work, latched in its window; a failure or a panic while deciding is
    /// `Unconfirmed`.
    async fn decide(&self, shutdown: Arc<Shutdown>) {
        match panic_as_error(self.await_receipt(&shutdown)).await {
            Ok(verdict) => {
                if let Termination::Unconfirmed(left) = &verdict
                    && shutdown.cause == SealCause::PoolStop
                {
                    self.quarantine_unconfirmed(left);
                }
                shutdown.window.decide(verdict);
            }
            Err(error) => {
                if shutdown.cause == SealCause::PoolStop {
                    self.quarantine_unconfirmed(&[marathon_apple::cmd::device_commands::failure_text(error.failure())]);
                }
                shutdown.window.fail(error);
            }
        }
    }
    /// Waits for the receipt until the window's end, forcing in its reserve what has not ended; then what has not.
    async fn await_receipt(&self, shutdown: &Shutdown) -> VendorResult<Termination> {
        // The clock the window was sealed on.
        let clock = self.services.context.clock.clone();
        let deadline = shutdown.window.deadline;
        let reserve =
            marathon_apple::cmd::device_commands::force_reserve_millis(self.services.timeouts.cancelled_batch_millis);
        let graceful = deadline.saturating_sub(reserve);
        // D93 (review round 2): the verdict is these waits' outcome. Work not seen ended before the deadline is unconfirmed,
        // whatever a later look would find.
        let in_time = self.wait_for(shutdown, graceful, |finish| finish.drain).await?;
        let in_time = in_time || {
            self.stop_all(shutdown);
            let left = self
                .signal_finish
                .limit(deadline, |finish| finish.receipts)
                .saturating_sub(clock.now_millis())
                .max(0);
            let protected = VendorContext {
                cancellation: Signal::new(),
                ..self.services.context.clone()
            };
            let forced = shutdown.sessions.iter().filter(|s| s.ended().is_none()).map(|session| {
                let protected = protected.clone();
                async move {
                    let refusal = shutdown.cause.refusal(failure(
                        FailureKind::IllegalState,
                        format!("Device {} is being disposed", self.serial),
                    ));
                    let _ = session
                        .stop_refusing(marathon_apple::bin::java_duration_of_millis(left), &protected, refusal)
                        .await;
                }
            });
            let all = async {
                let (_, waited) = tokio::join!(
                    futures_util::future::join_all(forced),
                    self.wait_for(shutdown, deadline, |finish| finish.receipts)
                );
                waited
            };
            tokio::select! { biased;
                result = all => result?,
                _ = self.signal_finish.wait_for_signal(clock.as_ref(), |finish| finish.receipts) => false,
            }
        };
        let mut left = Vec::new();
        if shutdown.batches.iter().any(|b| b.done.completed().is_none()) {
            left.push("its batch has not ended".to_owned());
        }
        if shutdown.preparations.iter().any(|p| p.done.completed().is_none()) {
            left.push("a preparation has not ended".to_owned());
        }
        for transfer in &shutdown.transfers {
            match transfer.ended() {
                None => left.push("a send has not ended".to_owned()),
                Some(TransferCleanup::Unconfirmed(why)) => left.push(format!(
                    "a send's cleanup was not confirmed ({})",
                    why.message.as_deref().unwrap_or_default()
                )),
                Some(TransferCleanup::Confirmed) => {}
            }
        }
        left.extend(marathon_apple::cmd::device_commands::settle_pulls(
            shutdown.discarded_pull.as_slice(),
            &self.serial,
            false,
        ));
        for session in &shutdown.sessions {
            match session.ended() {
                None => left.push("an xcodebuild session has not ended".to_owned()),
                Some(false) => left.push("an xcodebuild session was not confirmed to have closed".to_owned()),
                Some(true) => {}
            }
        }
        for recording in &shutdown.recordings {
            match recording.ended() {
                None => left.push("a recorder has not ended".to_owned()),
                Some(false) => left.push("a recorder's exit was not confirmed".to_owned()),
                Some(true) => {}
            }
        }
        // D93 (round 10): every command it handed to the worker before the seal (or its batch's after it).
        left.extend(self.commands.handed_left());
        if !in_time {
            if left.is_empty() {
                left.push("its work was not seen to end before its window ended".to_owned());
            }
            return Ok(Termination::Unconfirmed(left));
        }
        Ok(if left.is_empty() {
            Termination::Confirmed
        } else {
            Termination::Unconfirmed(left)
        })
    }
    /// D93: stops everything in the receipt: the batch, the preparations, the sends (by the window's end). Idempotent.
    fn stop_all(&self, shutdown: &Shutdown) {
        let disposed = || {
            marathon_core::error::Cancellation::Requested(failure(
                FailureKind::JobCancelled,
                format!("Device {} is being disposed", self.serial),
            ))
        };
        for job in &shutdown.batches {
            job.signal.cancel(marathon_core::error::Cancellation::Requested(failure(
                FailureKind::JobCancelled,
                "LazyDeferredCoroutine was cancelled",
            )));
        }
        for preparation in &shutdown.preparations {
            preparation.signal.cancel(disposed());
        }
        for transfer in &shutdown.transfers {
            transfer.stop(
                disposed(),
                Some(
                    self.signal_finish
                        .limit(shutdown.window.deadline, |finish| finish.receipts),
                ),
            );
        }
        if let Some(pull) = &shutdown.discarded_pull {
            pull.stop(
                marathon_apple::cmd::cancelled("Redundant batch stopped"),
                Some(
                    self.signal_finish
                        .limit(shutdown.window.deadline, |finish| finish.receipts),
                ),
            );
        }
        // A session registered before the seal that has not begun to open never will.
        for session in &shutdown.sessions {
            session.refuse_unopened(shutdown.cause.refusal(disposed().failure().clone()));
        }
        for recording in &shutdown.recordings {
            recording.request_stop(self.services.context.clock.as_ref(), Some(shutdown.window.deadline));
        }
    }
    /// D93: seals the simulator if it is not yet, stops what it runs and returns its one verdict, decided at most once,
    /// within its window. Every caller (the cancelled call, the run's stop, disposal) reads the same verdict.
    pub(super) async fn finish_work(&self) -> Termination {
        let shutdown = self.seal();
        self.stop_all(&shutdown);
        shutdown.window.verdict().await
    }
    /// Waits up to `millis` for everything in the receipt, and then for the last xcodebuild session's producer (a batch
    /// opens its session itself); whether all of it ended. Nothing left: no wait, only a look.
    async fn wait_for(
        &self,
        receipt: &Shutdown,
        until: i64,
        cutoff: fn(marathon_core::signal_finish::SignalFinish) -> i64,
    ) -> VendorResult<bool> {
        let clock = &self.services.context.clock;
        let deadline = self
            .signal_finish
            .limit(receipt.window.deadline, |finish| finish.receipts);
        let ended = || {
            receipt.batches.iter().all(|b| b.done.completed().is_some())
                && receipt.preparations.iter().all(|p| p.done.completed().is_some())
                && receipt
                    .transfers
                    .iter()
                    .chain(&receipt.discarded_pull)
                    .all(|t| t.ended().is_some())
                && receipt.sessions.iter().all(|s| s.ended().is_some())
                && receipt.recordings.iter().all(|r| r.ended().is_some())
                && self.commands.handed_ended()
        };
        let millis = until.saturating_sub(clock.now_millis());
        if ended() {
            // A look after the deadline counts for nothing.
            return Ok(clock.now_millis() <= deadline);
        }
        if millis <= 0 {
            return Ok(false);
        }
        let cells: Vec<_> = receipt
            .batches
            .iter()
            .map(|b| b.done.clone())
            .chain(receipt.preparations.iter().map(|p| p.done.clone()))
            .collect();
        let transfers: Vec<_> = receipt
            .transfers
            .iter()
            .chain(&receipt.discarded_pull)
            .cloned()
            .collect();
        let sessions = receipt.sessions.clone();
        let recordings = receipt.recordings.clone();
        let commands = self.commands.clone();
        // Joining observes completion, not the jobs' results; the timeout only bounds this wait.
        let timed = clock.with_timeout_or_null(
            Signal::new(),
            millis,
            Box::new(move |signal| {
                Box::pin(async move {
                    for done in cells {
                        match done.wait_in(signal.clone()).await {
                            Err(VendorError::Cancelled(reason)) if done.completed().is_none() => {
                                return Err(VendorError::Cancelled(reason));
                            }
                            _ => {}
                        }
                    }
                    for transfer in transfers {
                        if let Err(VendorError::Cancelled(reason)) = transfer.wait_in(signal.clone()).await
                            && transfer.ended().is_none()
                        {
                            return Err(VendorError::Cancelled(reason));
                        }
                    }
                    for session in sessions {
                        tokio::select! { biased;
                            reason = signal.cancelled() => return Err(VendorError::Cancelled(reason)),
                            _ = session.wait_ended() => {}
                        }
                    }
                    for recording in recordings {
                        tokio::select! { biased;
                            reason = signal.cancelled() => return Err(VendorError::Cancelled(reason)),
                            _ = recording.wait_for_receipt() => {}
                        }
                    }
                    commands.wait_handed(signal).await
                })
            }),
        );
        let finished = tokio::select! { biased;
            result = timed => result?.is_some(),
            _ = self.signal_finish.wait_for_signal(clock.as_ref(), cutoff) => false,
        };
        let received_in_time = self
            .signal_finish
            .current()
            .is_none_or(|finish| clock.now_millis() <= finish.receipts);
        Ok(finished && received_in_time && ended())
    }
    /// D93: the simulator's lifecycle and lease are no longer safe: once, one WARN (`warning`), its commands revoked with
    /// `why`, its lease quarantined in its connection factory now, and the simulator retired.
    fn quarantine(&self, warning: String, why: String) {
        if self.mark_quarantined(&why) {
            let level = if self.signal_finish.current().is_some() {
                Level::ERROR
            } else {
                Level::WARN
            };
            self.log(level, warning, None);
        }
    }
    fn mark_quarantined(&self, why: &str) -> bool {
        {
            let mut state = self.state();
            if state.quarantined {
                return false;
            }
            state.quarantined = true;
            state.retired = true;
        }
        self.commands.quarantine(failure(
            FailureKind::IllegalState,
            format!("Device {}: {why}", self.serial),
        ));
        true
    }
    /// D93: what could not be confirmed to have ended.
    fn quarantine_unconfirmed(&self, left: &[String]) {
        let limit = marathon_core::error::duration_for_log(marathon_apple::bin::java_duration_of_millis(
            self.services.timeouts.cancelled_batch_millis,
        ));
        self.quarantine(
            format!(
                "Device {}'s work was not confirmed to have ended within {limit} ({}); not running its on-dispose lifecycle, sending it no further command and keeping its connection out of use",
                self.serial,
                left.join(", "),
            ),
            format!("its work was not confirmed to have ended: {}", left.join(", ")),
        );
    }
    /// D93: the on-dispose lifecycle of a simulator whose work was confirmed to have ended. After the run's stop, within
    /// what is left of its window, and at least its force reserve (5 s of 70), within any provider deadline.
    /// Outside a run stop the lifecycle shares the original device window. An unconfirmed command quarantines the lease.
    async fn run_on_dispose(
        &self,
        shutdown: &Shutdown,
        pool_deadline: Option<i64>,
        mid_run: bool,
    ) -> VendorResult<VendorResult<()>> {
        if let Some(bin) = &self.services.vendor.xctrun_lite {
            let stop_ctx = VendorContext {
                cancellation: marathon_core::executor::shared::Signal::new(),
                ..self.services.context.clone()
            };
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(8),
                marathon_apple::cmd::device_commands::as_lifecycle(
                    self.stop_xctrun_lite_best_effort(bin, &stop_ctx),
                ),
            )
            .await;
        }
        let configured = self.run_configured_on_dispose(shutdown, pool_deadline).await?;
        if !mid_run && shutdown.cause != SealCause::Disposal {
            let (now, deadline) = self.on_dispose_deadline(shutdown, false, pool_deadline);
            self.shut_down_busy_video_by(now, deadline).await;
        }
        Ok(configured)
    }
    /// D93: the window's end for the on-dispose lifecycle, on the vendor clock, and now. `floor`: a run-stopped device's
    /// lifecycle keeps at least the force reserve; D98's extra shutdown never does.
    fn on_dispose_deadline(&self, shutdown: &Shutdown, floor: bool, pool_deadline: Option<i64>) -> (i64, i64) {
        let clock = self.services.context.clock.clone();
        let reserve =
            marathon_apple::cmd::device_commands::force_reserve_millis(self.services.timeouts.cancelled_batch_millis);
        let now = clock.now_millis();
        // A pool may have finished long before the provider gets here. Its early
        // receipt bounded the batch, not this run-end lifecycle.
        let left = pool_deadline.unwrap_or(shutdown.window.deadline).saturating_sub(now);
        let left = if shutdown.by_run_stop && floor {
            left.max(reserve)
        } else {
            left
        };
        let left = left.min(self.state().provider_deadline.unwrap_or(i64::MAX).saturating_sub(now));
        let deadline = self
            .signal_finish
            .limit(now.saturating_add(left), |finish| finish.devices);
        (now, deadline)
    }
    async fn run_configured_on_dispose(
        &self,
        shutdown: &Shutdown,
        pool_deadline: Option<i64>,
    ) -> VendorResult<VendorResult<()>> {
        let actions = &self.services.vendor.lifecycle_configuration.on_dispose;
        if actions.is_empty() || !self.connected() {
            return Ok(Ok(()));
        }
        let limit = marathon_core::error::duration_for_log(marathon_apple::bin::java_duration_of_millis(
            self.services.timeouts.cancelled_batch_millis,
        ));
        let lifecycle_cut = |device: &Self, why: &str| {
            device.quarantine(
                format!(
                    "Device {}'s on-dispose lifecycle {why} within its {limit} window; sending it no further command and keeping its connection out of use",
                    device.serial
                ),
                format!("its on-dispose lifecycle {why} within its window"),
            )
        };
        let clock = self.services.context.clock.clone();
        let (now, deadline) = self.on_dispose_deadline(shutdown, true, pool_deadline);
        if deadline <= now {
            lifecycle_cut(self, "had no time left to run");
            return Ok(Ok(()));
        }
        // D93 (review rounds 2, 3): at the bound the disposal stops waiting for the lifecycle, and does not drop it: it runs
        // in a task of the simulator's own, cancelled there, so that a command whose reply is pending still gets its
        // executor's own bounded cleanup (D30's close; U154's CLOSE for an exec with no reply) rather than being cut off.
        // A command deaf to its cancellation is left to that cleanup and to the quarantine.
        let signal = Signal::new();
        let context = VendorContext {
            cancellation: signal.clone(),
            ..self.services.context.clone()
        };
        // D84: a panic reported by the spawned lifecycle still belongs to the
        // disposal. Ordinary command errors keep disposal's best-effort policy.
        let ran = SharedDeferred::new();
        let task = {
            let (device, actions, ran) = (self.this()?, actions.clone(), ran.clone());
            self.retained
                .spawn_published_interruptible(self.services.runtime.as_ref(), ran, async move {
                    Ok(
                        marathon_apple::cmd::device_commands::as_lifecycle(device.handle_lifecycle(&actions, &context))
                            .await,
                    )
                })
        };
        let ended = tokio::select! { biased;
            ended = ran.wait() => Some(ended),
            _ = self.signal_finish.wait(clock.as_ref(), deadline, |finish| finish.devices) => None,
        };
        match ended {
            Some(ended) => {
                return Ok((*ended?).clone());
            }
            None => {
                let reason = marathon_core::error::Cancellation::Requested(failure(
                    FailureKind::JobCancelled,
                    format!("Device {}'s on-dispose lifecycle ran out of its window", self.serial),
                ));
                signal.cancel(reason.clone());
                lifecycle_cut(self, "did not end");
                if !shutdown.by_run_stop {
                    task.interrupt(reason);
                }
            }
        }
        Ok(Ok(()))
    }
    /// D98 (x102): the run's end for a simulator whose current device object was disposed of during the run (its
    /// recovery failed, or it was lost too often), which therefore had no run-end disposal of its own. The provider's
    /// termination calls it for that object after its disposal and before its lease's release, within the termination's
    /// deadline (set by `seal_for_termination`), as the run-end disposal would have; it does nothing for any other object.
    pub(crate) async fn shut_down_busy_video_after_disposal(&self) {
        let (mid_run, provider_deadline) = {
            let state = self.state();
            let mid_run = state
                .shutdown
                .as_ref()
                .is_some_and(|s| matches!(s.cause, SealCause::Disposal | SealCause::PoolStop));
            (mid_run, state.provider_deadline)
        };
        let Some(provider_deadline) = provider_deadline.filter(|_| mid_run && self.disposed()) else {
            return;
        };
        let now = self.services.context.clock.now_millis();
        let deadline = self.signal_finish.limit(provider_deadline, |finish| finish.devices);
        self.shut_down_busy_video_by(now, deadline).await;
    }
    /// D98: at run end, shut down a busy-video simulator so the next run boots it clean.
    /// Leave the force reserve to lease release. A cut or failure does not quarantine it.
    /// At most once per simulator and run, whichever of its device objects asks (x102).
    async fn shut_down_busy_video_by(&self, now: i64, deadline: i64) {
        let configured = &self.services.vendor.lifecycle_configuration.on_dispose;
        if configured
            .iter()
            .any(|action| matches!(action, LifecycleAction::Shutdown | LifecycleAction::Erase))
            || !self.connected()
            || self.quarantined()
            || !self.services.busy_video.claim_run_end(&self.video_key)
        {
            return;
        }
        let busy = |what: &str| {
            format!(
                "Simulator {}'s video service is busy and {what} at the end of the run. Restart the simulator before recording on it again.",
                self.udid
            )
        };
        // D97: after a signal the finish is for the exit (Kotlin's 30 s limit), not for a cold-boot preparation.
        if self.signal_finish.current().is_some() {
            self.log_busy_video(Level::WARN, busy("there was no time left to shut it down"));
            return;
        }
        let shutdown_millis = self
            .services
            .vendor
            .timeout_configuration
            .shutdown
            .to_millis()
            .unwrap_or(i64::MAX);
        // It ends the force reserve before the window does, so that the lease release after it keeps that much time.
        let reserve =
            marathon_apple::cmd::device_commands::force_reserve_millis(self.services.timeouts.cancelled_batch_millis);
        let deadline = deadline.saturating_sub(reserve);
        // x101: the shutdown timeout defaults to the shell timeout, which may be longer than the whole window, while a
        // shutdown takes seconds. The window, not the timeout, bounds it: it starts with at least the shorter of its
        // timeout and twice the force reserve (10 s of 70) left, and is cut where the window ends.
        if deadline.saturating_sub(now) < shutdown_millis.min(reserve.saturating_mul(2)) {
            self.log_busy_video(Level::WARN, busy("there was no time left to shut it down"));
            return;
        }
        let signal = Signal::new();
        let context = VendorContext {
            cancellation: signal.clone(),
            ..self.services.context.clone()
        };
        let ran = SharedDeferred::new();
        let Ok(device) = self.this() else {
            return;
        };
        let _task =
            self.retained
                .spawn_published_interruptible(self.services.runtime.as_ref(), ran.clone(), async move {
                    Ok(marathon_apple::cmd::device_commands::as_lifecycle(device.shutdown_device(&context)).await)
                });
        let clock = self.services.context.clock.clone();
        let ended = tokio::select! { biased;
            ended = ran.wait() => Some(ended),
            _ = self.signal_finish.wait(clock.as_ref(), deadline, |finish| finish.devices) => None,
        };
        let (level, message) = match ended.as_ref().map(|ended| ended.as_ref().map(|result| result.as_ref())) {
            Some(Ok(Ok(true))) => (
                Level::INFO,
                format!(
                    "Simulator {} shut down at the end of the run because its video service was busy; its next run boots it again",
                    self.udid
                ),
            ),
            Some(Ok(Ok(false))) => (Level::WARN, busy("it did not shut down")),
            Some(Ok(Err(error))) | Some(Err(error)) => (
                Level::WARN,
                busy(&format!("it could not be shut down ({})", error.failure().for_log())),
            ),
            None => {
                // The command, cancelled, ends with its executor's own bounded cleanup; the disposal does not wait.
                signal.cancel(marathon_core::error::Cancellation::Requested(failure(
                    FailureKind::JobCancelled,
                    format!("Simulator {}'s shutdown ran out of its window", self.udid),
                )));
                (Level::WARN, busy("its shutdown did not finish within its window"))
            }
        };
        self.log_busy_video(level, message);
    }
    /// The earlier of the run stop's device deadline and provider termination's deadline.
    pub fn shutdown_deadline(&self) -> Option<i64> {
        let state = self.state();
        let run_stop = state
            .shutdown
            .as_ref()
            .filter(|s| s.by_run_stop)
            .map(|s| s.window.deadline);
        run_stop
            .into_iter()
            .chain(state.provider_deadline)
            .chain(self.signal_finish.current().map(|finish| finish.devices))
            .min()
    }
    /// Cancels the batch, the preparations and the sends given and waits for all of them within one bound, the cancelled
    /// batch's. U179: it waits on their completion cells, not on the retained tasks, which also hold disposal itself.
    /// D91: a send's cell is its receipt, which its owner ends however long ago its caller stopped waiting.
    pub(super) async fn stop_and_join(
        &self,
        batch: Option<Arc<BatchJob>>,
        preparations: Vec<Arc<prepare::PreparationJob>>,
        transfers: Vec<Arc<marathon_apple::cmd::TransferReceipt>>,
        context: &VendorContext,
    ) -> VendorResult<()> {
        if let Some(job) = &batch {
            job.signal.cancel(marathon_core::error::Cancellation::Requested(failure(
                FailureKind::JobCancelled,
                "LazyDeferredCoroutine was cancelled",
            )));
        }
        for preparation in &preparations {
            preparation
                .signal
                .cancel(marathon_core::error::Cancellation::Requested(failure(
                    FailureKind::JobCancelled,
                    format!("Device {} is being disposed", self.serial),
                )));
        }
        // D91: a send's cleanup is to have ended where this wait does, if not sooner by the bridge's own bound.
        let by = context
            .clock
            .now_millis()
            .saturating_add(self.services.timeouts.cancelled_batch_millis);
        for transfer in &transfers {
            transfer.stop(
                marathon_core::error::Cancellation::Requested(failure(
                    FailureKind::JobCancelled,
                    format!("Device {} is being disposed", self.serial),
                )),
                Some(by),
            );
        }
        let cells: Vec<_> = batch
            .iter()
            .map(|job| job.done.clone())
            .chain(preparations.iter().map(|p| p.done.clone()))
            .collect();
        if cells.is_empty() && transfers.is_empty() {
            return Ok(());
        }
        let sends = transfers.clone();
        // Joining observes completion, not the jobs' results; the timeout only bounds this wait.
        let finished = context
            .clock
            .with_timeout_or_null(
                Signal::new(),
                self.services.timeouts.cancelled_batch_millis,
                Box::new(move |signal| {
                    Box::pin(async move {
                        for done in cells {
                            match done.wait_in(signal.clone()).await {
                                Err(VendorError::Cancelled(reason)) if done.completed().is_none() => {
                                    return Err(VendorError::Cancelled(reason));
                                }
                                _ => {}
                            }
                        }
                        for send in sends {
                            if let Err(VendorError::Cancelled(reason)) = send.wait_in(signal.clone()).await
                                && send.ended().is_none()
                            {
                                return Err(VendorError::Cancelled(reason));
                            }
                        }
                        Ok(())
                    })
                }),
            )
            .await?
            .is_some();
        if finished {
            return Ok(());
        }
        let limit = marathon_core::error::duration_for_log(marathon_apple::bin::java_duration_of_millis(
            self.services.timeouts.cancelled_batch_millis,
        ));
        if batch.is_some_and(|job| job.done.completed().is_none()) {
            self.log(
                Level::WARN,
                format!(
                    "Cancelled batch on {} has not finished within {limit}, taking the device out of the run",
                    self.serial,
                ),
                None,
            );
            self.retire();
        }
        if preparations.iter().any(|p| p.done.completed().is_none()) {
            self.log(
                Level::WARN,
                format!(
                    "Cancelled preparation of {} has not finished within {limit}, disposing of the simulator anyway",
                    self.serial,
                ),
                None,
            );
        }
        if transfers.iter().any(|t| t.ended().is_none()) {
            self.log(
                Level::WARN,
                format!(
                    "Cancelled send to {} has not finished within {limit}, disposing of the simulator anyway",
                    self.serial,
                ),
                None,
            );
        }
        Ok(())
    }
    pub async fn await_session_closed(
        &self,
        timeout: jcompat::jtime::Duration,
        context: &VendorContext,
    ) -> VendorResult<bool> {
        let session = self.state().last_session.clone();
        match session {
            Some(session) => session.await_closed(timeout, context).await,
            None => Ok(true),
        }
    }
    pub async fn dispose_and_join(&self) -> VendorResult<()> {
        let started = SharedDeferred::new();
        let (current, shutdown, owner, provider_deadline) = {
            let mut state = self.state();
            let owner = state.disposal.is_none();
            let current = state.disposal.get_or_insert_with(|| started.clone()).clone();
            // U179: from here on no preparation starts (`prepare_device` checks `disposal` under this lock), and, D91, no
            // send (`send_stop`). D93: the window is the one the run's stop sealed, or starts with this first disposal.
            let shutdown = self.seal_locked(&mut state, SealCause::Disposal, None);
            (current, shutdown, owner, state.provider_deadline)
        };
        if owner {
            let device = self.this()?;
            let done = started.clone();
            // The earlier work receipt and the disposal are separate, but all
            // steps of this disposal share one deadline.
            let pool_deadline = (shutdown.cause == SealCause::PoolStop).then(|| {
                self.services
                    .context
                    .clock
                    .now_millis()
                    .saturating_add(self.services.timeouts.cancelled_batch_millis)
            });
            let mid_run = pool_deadline.is_some() && provider_deadline.is_none();
            // Disposal is protected and separately owned even if an async adapter is dropped.
            self.retained.spawn(self.services.runtime.as_ref(), async move {
                // D84: a panic is published to every caller too; the device is then as disposed as the panic left it.
                let outcome = panic_as_error(async {
                    // D93: only work confirmed to have ended lets the on-dispose lifecycle run, within the window.
                    // D93 (round 9): a pull still running keeps the lifecycle from running beside it, as unconfirmed work
                    // does; one left after the artifact drain is stopped (D91's bound).
                    let verdict = device.finish_work().await;
                    // D93 (round 10): the look at its pulls closes them, under the lock they register under: a pull
                    // asked for after it is refused as it starts (an undelivered artifact), whatever the seal's cause.
                    let pulls = {
                        let state = device.state();
                        device.commands.close_pulls(failure(
                            FailureKind::IllegalState,
                            format!("Device {} is being disposed", device.serial),
                        ));
                        state.pulls.snapshot()
                    };
                    if let Some(finish) = device.signal_finish.current() {
                        marathon_apple::cmd::device_commands::wait_for_receipts(
                            &pulls,
                            device.services.context.clock.as_ref(),
                            finish.receipts,
                        )
                        .await;
                    }
                    let mut pulls_left = marathon_apple::cmd::device_commands::settle_pulls(
                        &pulls,
                        &device.serial,
                        shutdown.cause.stops_pulls() && !mid_run,
                    );
                    if shutdown.cause == SealCause::PoolStop && matches!(verdict, Termination::Confirmed)
                        && !device.quarantined() && pulls_left.is_empty()
                    {
                        // The artifact caller may be done before its transport publishes the receipt.
                        let (_, deadline) = device.on_dispose_deadline(&shutdown, false, pool_deadline);
                        let clock = device.services.context.clock.as_ref();
                        let cleanup = device.commands.artifact_cleanup_receipts();
                        tokio::select! { biased;
                            () = marathon_apple::cmd::device_commands::wait_for_receipts(&cleanup, clock, deadline) => {}
                            _ = device.signal_finish.wait_for_signal(clock, |finish| finish.receipts) => {}
                        }
                        pulls_left.extend(device.commands.artifact_cleanup_left());
                    }
                    match verdict {
                        Termination::Confirmed if device.quarantined() => {}
                        Termination::Confirmed if pulls_left.is_empty() => {
                            return device.run_on_dispose(&shutdown, pool_deadline, mid_run).await;
                        }
                        Termination::Confirmed => device.quarantine_unconfirmed(&pulls_left),
                        Termination::Unconfirmed(left) => device.quarantine_unconfirmed(&left),
                    }
                    Ok(Ok(()))
                })
                .await;
                match outcome {
                    Ok(Ok(())) => {
                        done.complete(Ok(()));
                    }
                    Ok(Err(error)) => {
                        device.log(
                            Level::DEBUG,
                            "Error closing command executor",
                            Some(error.failure().clone()),
                        );
                        done.complete(Ok(()));
                    }
                    Err(panic) => {
                        device.log(Level::ERROR, "Disposal failed", Some(panic.failure().clone()));
                        // D93: a disposal that panicked has confirmed nothing.
                        device.quarantine_unconfirmed(&[marathon_apple::cmd::device_commands::failure_text(
                            panic.failure(),
                        )]);
                        done.complete(Err(panic));
                    }
                }
                Ok(())
            });
        }
        // A disposal already underway may have started before the provider supplied its deadline.
        if !owner && let Some(deadline) = provider_deadline {
            let clock = &self.services.context.clock;
            return tokio::select! { biased;
                result = current.wait() => result.map(|_| ()),
                _ = clock.delay(deadline.saturating_sub(clock.now_millis()), Signal::new()) => {
                    if self.quarantine_after_provider_timeout(deadline) {
                        self.log(Level::WARN, format!("Device {} disposal timed out. Keeping its lease quarantined.", self.serial), None);
                    }
                    Ok(())
                }
            };
        }
        current.wait().await?;
        Ok(())
    }
}
