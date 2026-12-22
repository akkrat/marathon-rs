//! Port of vendor/vendor-apple/ios/src/main/kotlin/com/malinskiy/marathon/apple/ios/AppleSimulatorDevice.kt

use super::*;
use jcompat::jtime::Duration;
use marathon_apple::{
    cmd::{
        CommandExecutor, CommandResult, failure,
        write_file::{MAX_WRITTEN_FILE_SIZE, write_file},
    },
    worker_commands,
};
use marathon_config::vendor::IosPermission;
use marathon_core::{
    runtime::CancellationSignal,
    screenshot::{RgbaFrame, Rotation, Screenshottable},
    transfer::TransferMeasurement,
};
use marathon_error::{FailureKind, ReportKind};
use std::path::Path;

pub(super) async fn blocking<T: Send + 'static>(
    runtime: &dyn VendorRuntime,
    body: impl FnOnce() -> VendorResult<T> + Send + 'static,
) -> VendorResult<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = runtime.spawn_blocking(Box::new(move || {
        let _ = tx.send(body());
        Ok(())
    }));
    task.join().await?;
    rx.await
        .map_err(|e| VendorError::Other(failure(FailureKind::IllegalState, e.to_string())))?
}
fn io_error(error: std::io::Error) -> VendorError {
    VendorError::Other(failure(FailureKind::Io, error.to_string()))
}
fn decode_screenshot(bytes: &[u8]) -> VendorResult<Option<RgbaFrame>> {
    match image::load_from_memory(bytes) {
        Ok(image) => Ok(Some(image.to_rgba8())),
        Err(image::ImageError::Unsupported(_)) => Ok(None),
        Err(error) => Err(VendorError::Other(failure(
            FailureKind::Report(ReportKind::ImageIo),
            error.to_string(),
        ))),
    }
}
impl AppleSimulatorDevice {
    async fn remote_screenshot_bytes(&self, context: &VendorContext) -> VendorResult<Option<Vec<u8>>> {
        let cfg = &self
            .services
            .vendor
            .screen_record_configuration
            .screenshot_configuration;
        let path = self.remote.remote_screenshot(&self.udid, cfg.screenshot_type);
        self.bin
            .xcrun
            .simctl
            .io
            .screenshot_ssh(&self.udid, &path, cfg.screenshot_type, cfg.display, cfg.mask, context)
            .await
    }

    pub(crate) async fn worker_supervised(&self) -> VendorResult<bool> {
        self.executor.worker_supervised().await
    }

    pub(crate) async fn uses_legacy_recording(&self) -> VendorResult<bool> {
        Ok(self.executor.has_worker_supervisor() && !self.executor.worker_supervised().await?)
    }

    pub(crate) async fn stop_legacy_recording_if_present(&self, context: &VendorContext) -> VendorResult<bool> {
        let path = self.remote.remote_video_pidfile();
        let pid = self.read_textfile(&path, context).await?;
        let Some(pid) = pid.as_deref().map(str::trim).filter(|pid| !pid.is_empty()) else {
            return Ok(false);
        };
        if !self.stop_legacy_recording(context).await? {
            return Ok(false);
        }
        self.log(Level::DEBUG, format!("stopped video recording pid={pid}"), None);
        Ok(true)
    }

    pub(super) fn start_legacy_recording<'a>(
        &'a self,
        path: &'a str,
        context: &'a VendorContext,
    ) -> VendorFuture<'a, Option<CommandResult>> {
        Box::pin(async move {
            let cfg = &self.services.vendor.screen_record_configuration.video_configuration;
            self.bin
                .xcrun
                .simctl
                .io
                .record_video_nohup(
                    &self.udid,
                    path,
                    cfg.codec,
                    cfg.display,
                    cfg.mask,
                    &self.remote.remote_video_pidfile(),
                    context,
                )
                .await
        })
    }
    fn stop_legacy_recording<'a>(&'a self, context: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            let path = self.remote.remote_video_pidfile();
            let result = self
                .execute_worker_command(
                    vec![
                        "sh".into(),
                        "-c".into(),
                        format!("kill -s INT $(cat {path}) && lsof -p $(cat {path}) +r 1 &>/dev/null"),
                    ],
                    context,
                )
                .await?;
            // D17: `lsof +r 1` exits 1 when the recorder is already gone at its first pass (it exits
            // 6-31 ms after the INT, before lsof starts), so Kotlin reports failure, keeps the pidfile and the next
            // recording is lost (A96). A failed stop counts as done only when `ps -p` finds no such pid; probing the
            // pid rather than trusting the INT keeps a live recorder, a probe error and a reused pid on the
            // warn-and-keep path.
            let stopped = result.as_ref().is_some_and(CommandResult::successful) || {
                let probe = self
                    .execute_worker_command(
                        vec!["sh".into(), "-c".into(), format!("ps -p $(cat {path}) -o pid=")],
                        context,
                    )
                    .await;
                match probe {
                    // `ps` on an invalid pid also exits 1 with empty stdout, but it says so on stderr.
                    Ok(probe) => probe.is_some_and(|r| {
                        r.exit_code == Some(1)
                            && r.combined_stdout().trim().is_empty()
                            && r.combined_stderr().is_empty()
                    }),
                    Err(e @ VendorError::Cancelled(_)) => return Err(e),
                    // A probe that could not run keeps the warn-and-keep path instead of aborting the listener.
                    Err(_) => false,
                }
            };
            if !stopped {
                self.log(
                    Level::WARN,
                    format!(
                        "error while killing recording process, stdout={} stderr={}, exitCode={}",
                        result
                            .as_ref()
                            .map(|r| r.combined_stdout())
                            .unwrap_or_else(|| "null".into()),
                        result
                            .as_ref()
                            .map(|r| r.combined_stderr())
                            .unwrap_or_else(|| "null".into()),
                        result
                            .as_ref()
                            .and_then(|r| r.exit_code)
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "null".into())
                    ),
                    None,
                );
                return Ok(false);
            }
            self.remote.remove_remote_path(&path, context).await?;
            Ok(true)
        })
    }
    pub async fn critical_listener_command(
        &self,
        command: Vec<String>,
        context: &VendorContext,
    ) -> VendorResult<CommandResult> {
        self.commands
            .critical_execute(
                marathon_apple::cmd::CommandRequest::new(command, Duration::of_seconds(7 * 24 * 60 * 60)),
                context.clone(),
            )
            .await
    }
    pub fn services(&self) -> &SimulatorServices {
        &self.services
    }
    pub(crate) fn setup_failure(&self, message: String) -> VendorError {
        super::setup::setup_error(message)
    }
    /// D54: a send to this simulator ends on its caller's cancellation or when the simulator's own connection is lost.
    /// D91: and when disposal stops it: registered before the send starts, under the lock disposal installs itself with,
    /// so disposal either waits for it, whoever else does, or it never starts.
    fn send_stop(&self, context: &VendorContext) -> marathon_apple::cmd::TransferStop {
        let receipt = marathon_apple::cmd::TransferReceipt::new();
        {
            let mut state = self.state();
            if let Some(refusal) = state.refusal(&self.serial) {
                receipt.stop(
                    marathon_core::error::Cancellation::Requested(failure(FailureKind::IllegalState, refusal)),
                    None,
                );
            } else {
                // D93: a send whose cleanup was not confirmed is kept, so that the simulator's stop still counts it.
                state
                    .transfers
                    .retain(|t| t.ended() != Some(marathon_apple::cmd::TransferCleanup::Confirmed));
                state.transfers.push(receipt.clone());
            }
        }
        marathon_apple::cmd::send_stop(self.executor.as_ref(), context).owned_by(receipt)
    }
    /// D93 (round 7): a send that this simulator's seal stopped or refused is what the seal's cause says, whatever its
    /// caller's state: a device failure after a disposal outside a run's stop (discovery then takes another device, D53),
    /// a cancellation after the run's stop.
    fn leaving_send(&self, error: VendorError) -> VendorError {
        match error {
            VendorError::Cancelled(reason) => match self.state().shutdown.as_ref().map(|s| s.cause) {
                Some(cause) => cause.refusal(reason.failure().clone()),
                None => VendorError::Cancelled(reason),
            },
            other => other,
        }
    }
    /// D54: a receive from it ends only when that connection is lost.
    /// D93 (round 8): also the simulator's pull gate, closed by a disposal's seal or a quarantine.
    /// D93 (round 9): registered with the simulator, as a send is, so that its disposal finds it if it still runs.
    fn receive_stop(&self) -> marathon_apple::cmd::TransferStop {
        let receipt = self.state().pulls.register(self.services.context.clock.clone());
        marathon_apple::cmd::receive_stop_gated(self.executor.as_ref(), self.commands.pull_signal())
            .on_worker(self.executor.clone())
            .owned_by(receipt)
    }
    pub(crate) async fn pull_device_log(&self, src: &str, dst: &Path) -> VendorResult<bool> {
        let transfer = self.bridge.receive_device_log(src, dst, self.receive_stop());
        self.finish_file_pull(src, dst, transfer).await
    }
    async fn finish_file_pull(&self, src: &str, dst: &Path, transfer: VendorFuture<'_, bool>) -> VendorResult<bool> {
        let received = self
            .measurement()
            .measure_delivery(
                jcompat::file_manager::file_path(dst.to_string_lossy().as_ref()),
                transfer,
                false,
            )
            .await;
        self.gated_pull(received, src)
    }
    /// U267: `pull_file` of a file published only if `check` accepts it, in the receive's D97 stage.
    pub async fn pull_checked(
        &self,
        src: &str,
        dst: &Path,
        check: marathon_apple::cmd::ReceiveCheck,
    ) -> VendorResult<marathon_apple::cmd::Received> {
        use marathon_apple::cmd::Received;
        let received = self
            .measurement()
            .measure_delivery_by(
                jcompat::file_manager::file_path(dst.to_string_lossy().as_ref()),
                self.bridge.receive_checked(src, dst, self.receive_stop(), check),
                |received| *received == Received::Published,
            )
            .await;
        self.gated(received, src, Received::NotReceived)
    }
    /// D93 (round 8): a pull the simulator's pull gate refused or stopped is an undelivered artifact, with a WARN.
    fn gated_pull(&self, received: VendorResult<bool>, src: &str) -> VendorResult<bool> {
        self.gated(received, src, false)
    }
    fn gated<T>(&self, received: VendorResult<T>, src: &str, not_received: T) -> VendorResult<T> {
        match received {
            Err(VendorError::Cancelled(reason)) if self.commands.is_gate_cancellation(&reason) => {
                self.log(
                    Level::WARN,
                    format!(
                        "Not receiving {src} from {}: {}",
                        self.serial,
                        reason.failure().for_log()
                    ),
                    None,
                );
                Ok(not_received)
            }
            other => other,
        }
    }
    fn measurement(&self) -> TransferMeasurement {
        let logging = self.services.logging.clone();
        TransferMeasurement {
            io: self.services.runtime.clone(),
            clock: self.services.wall.clone(),
            logger: self.logger.clone(),
            serial: self.serial.as_str().into(),
            log: Arc::new(move |logger, level, message, cause| {
                if logging.enabled(logger, level) {
                    (logging.sink)(logger, level, message.to_owned(), cause.cloned());
                }
            }),
        }
    }
    pub(crate) fn xctrun_lite_socket(&self) -> String {
        format!("/tmp/xctrun-{}.sock", self.udid)
    }

    pub(crate) fn low_memory_defaults_plist(&self) -> String {
        format!("{}/xcodebuild_defaults.plist", self.storage_path)
    }

    pub(crate) async fn prepare_low_memory_xcodebuild(&self, context: &VendorContext) -> VendorResult<()> {
        let empty_pp = format!("{}/empty_pp", self.storage_path);
        self.remote.create_remote_directory(Some(&empty_pp), context).await?;
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>DVTProvisioningProfileSearchPath</key>\n\
             \t<string>{empty_pp}</string>\n\
             </dict>\n\
             </plist>\n"
        );
        let dst = self.low_memory_defaults_plist();
        let written = write_file(
            self.commands.as_ref(),
            plist.as_bytes(),
            &dst,
            Duration::of_seconds(30),
            context.clone(),
            &self.services.logging,
        )
        .await?;
        if written {
            self.state().low_memory_defaults_ready = true;
        } else {
            self.state().low_memory_defaults_ready = false;
            self.log(
                Level::WARN,
                format!("Failed to write xcodebuild user defaults plist to {dst}"),
                None,
            );
        }
        Ok(())
    }

    pub(crate) async fn stop_xctrun_lite_best_effort(&self, binary: &str, context: &VendorContext) {
        let _ = self
            .execute_worker_command(
                vec![
                    binary.to_owned(),
                    "--stop".to_owned(),
                    "--socket".to_owned(),
                    self.xctrun_lite_socket(),
                ],
                context,
            )
            .await;
    }

    pub async fn import_media(&self, remote_path: &str, context: &VendorContext) -> VendorResult<bool> {
        Ok(self
            .bin
            .xcrun
            .simctl
            .media_service
            .add_media(&self.udid, remote_path, context)
            .await?
            .successful())
    }
    pub async fn grant(&self, permission: IosPermission, bundle: &str, context: &VendorContext) -> VendorResult<bool> {
        match permission {
            IosPermission::UserTracking | IosPermission::Pasteboard => {
                let env = self.state().env.clone().ok_or_else(|| setup::uninitialized("env"))?;
                let home = super::setup::env_value(&env, "HOME").unwrap_or_else(|| "null".into());
                let path = format!(
                    "{home}/Library/Developer/CoreSimulator/Devices/{}/data/Library/TCC/TCC.db",
                    self.udid
                );
                self.bin.sqlite3.query(&path, &format!("replace into access (service, client, client_type, auth_value, auth_reason, auth_version, flags) values ('{}','{bundle}',0,2,2,1,0);", permission.value()), true, context).await?;
                Ok(true)
            }
            _ => Ok(self
                .bin
                .xcrun
                .simctl
                .privacy
                .grant(&self.udid, permission, bundle, context)
                .await?
                .successful()),
        }
    }
    pub async fn clear_app_container(&self, bundle: &str, context: &VendorContext) -> VendorResult<()> {
        self.bin
            .xcrun
            .simctl
            .application
            .terminate_application(&self.udid, bundle, context)
            .await?;
        let path = self
            .bin
            .xcrun
            .simctl
            .application
            .container_path(
                &self.udid,
                bundle,
                marathon_apple::bin::xcrun::simctl::service::ContainerType::Data,
                context,
            )
            .await?;
        if path.successful() {
            self.remote
                .remove_remote_path(path.combined_stdout().trim(), context)
                .await?;
        } else {
            self.log(
                Level::WARN,
                format!(
                    "Failed to clear app container:\nstdout: {}\nstderr: {}",
                    path.combined_stdout(),
                    path.combined_stderr()
                ),
                None,
            );
        }
        Ok(())
    }
}
impl AppleDevice for AppleSimulatorDevice {
    fn discard_result_bundle(&self, batch: &BatchRef) -> bool {
        self.state()
            .discarded_batch
            .as_ref()
            .is_some_and(|discarded| Arc::ptr_eq(discarded, batch))
    }

    fn execute_test_request<'a>(
        &'a self,
        request: marathon_apple::test::TestRequest,
        session: Arc<marathon_apple::xcodebuild_session::XcodebuildSession>,
        context: &'a VendorContext,
    ) -> VendorFuture<'a, marathon_apple::xcodebuild_session::EventReceiver> {
        Box::pin(async move {
            {
                // D93: registered under the lock the seal takes, as a batch, a preparation and a send are: a sealed
                // simulator opens no session, and one opened before the seal is in the seal's receipt.
                // D93: a refusal is a device failure, as a batch's on a disposed simulator is: discovery takes another
                // device (D53) rather than reading an empty test list from a cancellation.
                let mut state = self.state();
                if let Some(refusal) = state.refusal_error(&self.serial) {
                    return Err(refusal);
                }
                if let Some(previous) = &state.last_session {
                    previous.check_closed(&self.serial)?;
                }
                // Live from here, before the lock is let go: a seal that comes next counts it.
                session.claim();
                state.sessions.retain(|s| s.ended() != Some(true));
                state.sessions.push(session.clone());
                state.last_session = Some(session.clone());
            }
            let mut request = request;
            if let Some(bin) = &self.services.vendor.xctrun_lite
                && request.tests.as_ref().is_some_and(|t| !t.is_empty())
            {
                request.xctrun_lite = Some(marathon_apple::test::XctrunLiteRequest {
                    binary: bin.clone(),
                    socket: self.xctrun_lite_socket(),
                    allure_out: request.xcresult.clone(),
                    reinstall_app: self.services.vendor.data_container_clear,
                });
                if let Some(dev_dir) = self
                    .state()
                    .env
                    .as_deref()
                    .and_then(|env| super::setup::env_value(env, "DEVELOPER_DIR"))
                {
                    request.extra_env.insert("DEVELOPER_DIR".to_owned(), dev_dir);
                }
            } else if self.services.vendor.low_memory_xcodebuild {
                if self.state().low_memory_defaults_ready {
                    request
                        .extra_env
                        .insert("XCODE_USER_DEFAULTS_FILE".to_owned(), self.low_memory_defaults_plist());
                }
                request
                    .extra_env
                    .insert("MallocSpaceEfficient".to_owned(), "1".to_owned());
                request
                    .extra_env
                    .insert("MallocAggressiveMadvise".to_owned(), "1".to_owned());
                request.extra_env.insert("MallocLargeCache".to_owned(), "0".to_owned());
                request.extra_env.insert("MallocNanoZone".to_owned(), "0".to_owned());
                if self.arch() == marathon_apple::model::Arch::arm64 {
                    request.destination_arch = Some("arm64".to_owned());
                }
            }
            let args = self
                .services
                .vendor
                .xcodebuild_test_args
                .iter()
                .map(|(k, v)| (k.clone(), v.to_owned()))
                .collect::<Vec<_>>();
            Ok(marathon_apple::execute_test_request::execute_test_request(
                self.this()?,
                request,
                session,
                context.clone(),
                marathon_apple::execute_test_request::TestOutput {
                    label: format!("simulator {}", self.udid),
                    args: marathon_apple::bin::xcrun::xcodebuild::simulator_test_args(&args, self.xcode_version()),
                    timer: self.services.timer.clone(),
                    listeners: self.lines.clone(),
                    logging: self.services.logging.clone(),
                },
            ))
        })
    }
    fn udid(&self) -> &str {
        &self.udid
    }
    fn remote_file_manager(&self) -> &RemoteFileManager {
        &self.remote
    }
    fn storage_path(&self) -> &str {
        &self.storage_path
    }
    fn transport(&self) -> &Transport {
        &self.transport
    }
    fn sdk(&self) -> Sdk {
        self.sdk
    }
    fn binary_environment(&self) -> &AppleBinaryEnvironment {
        &self.bin
    }
    fn setup<'a>(&'a self, context: &'a VendorContext) -> VendorFuture<'a, ()> {
        Box::pin(async move {
            let cycle = Arc::new(WorkerProvisioningContext::new(
                self.transport.clone(),
                self.services.monotonic.clone(),
            ));
            let record = cycle
                .simulator(&self.udid, &self.bin, false, context)
                .await
                .map_err(|e| e.into_vendor())?;
            self.setup_record(&record, cycle, context).await
        })
    }
    fn execute_worker_command<'a>(
        &'a self,
        command: Vec<String>,
        context: &'a VendorContext,
    ) -> VendorFuture<'a, Option<CommandResult>> {
        worker_commands::execute_worker_command(
            self.commands.as_ref(),
            &self.services.vendor.timeout_configuration,
            command,
            context,
        )
    }
    fn push_file<'a>(&'a self, src: &'a Path, dst: &'a str, context: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            self.measurement()
                .measure_delivery(
                    jcompat::file_manager::file_path(src.to_string_lossy().as_ref()),
                    self.bridge.send_with(src, dst, self.send_stop(context)),
                    false,
                )
                .await
                .map_err(|error| self.leaving_send(error))
        })
    }
    fn pull_file<'a>(&'a self, src: &'a str, dst: &'a Path, _: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            let transfer = self.bridge.receive_with(src, dst, self.receive_stop());
            self.finish_file_pull(src, dst, transfer).await
        })
    }
    fn push_folder<'a>(&'a self, src: &'a Path, dst: &'a str, context: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            self.measurement()
                .measure_delivery(
                    jcompat::file_manager::file_path(src.to_string_lossy().as_ref()),
                    self.bridge.send_with(src, dst, self.send_stop(context)),
                    true,
                )
                .await
                .map_err(|error| self.leaving_send(error))
        })
    }
    fn pull_folder<'a>(&'a self, src: &'a str, dst: &'a Path, _: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            let received = self
                .measurement()
                .measure_delivery(
                    jcompat::file_manager::file_path(dst.to_string_lossy().as_ref()),
                    self.bridge.receive_with(src, dst, self.receive_stop()),
                    true,
                )
                .await;
            self.gated_pull(received, src)
        })
    }
    fn pull_bundle<'a>(&'a self, src: &'a str, dst: &'a Path, _: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            let receipt = {
                let mut state = self.state();
                if state
                    .discarded_batch
                    .as_ref()
                    .is_some_and(|batch| self.remote.remote_xcresult_file(batch) == src)
                {
                    return Ok(false);
                }
                let receipt = state.pulls.register(self.services.context.clock.clone());
                state.bundle_pulls.retain(|_, pull| {
                    pull.upgrade()
                        .is_some_and(|pull| pull.ended() != Some(marathon_apple::cmd::TransferCleanup::Confirmed))
                });
                state.bundle_pulls.insert(src.to_owned(), Arc::downgrade(&receipt));
                receipt
            };
            let stop = marathon_apple::cmd::receive_stop_gated(self.executor.as_ref(), self.commands.pull_signal())
                .on_worker(self.executor.clone())
                .owned_by(receipt);
            let received = self
                .measurement()
                .measure_delivery(
                    jcompat::file_manager::file_path(dst.to_string_lossy().as_ref()),
                    self.bridge.receive_bundle(src, dst, stop),
                    true,
                )
                .await;
            self.gated_pull(received, src)
        })
    }
    fn push_generated_file<'a>(
        &'a self,
        src: &'a Path,
        dst: &'a str,
        context: &'a VendorContext,
    ) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            if matches!(self.transport, Transport::Ssh { .. }) && !self.services.vendor.ssh.debug {
                let path = src.to_owned();
                let bytes = blocking(self.services.runtime.as_ref(), move || {
                    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_WRITTEN_FILE_SIZE as u64 {
                        return Ok(None);
                    }
                    std::fs::read(path).map(Some).map_err(io_error)
                })
                .await?;
                if let Some(bytes) = bytes
                    && write_file(
                        self.commands.as_ref(),
                        &bytes,
                        dst,
                        self.services.vendor.timeout_configuration.shell,
                        context.clone(),
                        &self.services.logging,
                    )
                    .await?
                {
                    return Ok(true);
                }
            }
            self.push_file(src, dst, context).await
        })
    }
    fn push_shared<'a>(&'a self, src: &'a Path, dst: &'a str, context: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            let path = src.to_owned();
            let folder = blocking(self.services.runtime.as_ref(), move || Ok(path.is_dir())).await?;
            self.shared_transfers
                .send(
                    &self.transport.id().to_owned(),
                    src,
                    dst,
                    self.send_stop(context),
                    || self.remote.exists(dst, context),
                    || async {
                        if folder {
                            self.push_folder(src, dst, context).await
                        } else {
                            self.push_file(src, dst, context).await
                        }
                    },
                )
                .await
        })
    }
    fn install<'a>(&'a self, path: &'a str, context: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            Ok(self
                .bin
                .xcrun
                .simctl
                .application
                .install(&self.udid, path, context)
                .await?
                .successful())
        })
    }
    fn get_screenshot<'a>(&'a self, _: Duration, dst: &'a Path, context: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move {
            if matches!(self.transport, Transport::Ssh { .. }) {
                let Some(bytes) = self.remote_screenshot_bytes(context).await? else {
                    return Ok(false);
                };
                let dst = dst.to_owned();
                return blocking(self.services.runtime.as_ref(), move || {
                    std::fs::write(dst, bytes).map_err(io_error)?;
                    Ok(true)
                })
                .await;
            }
            let cfg = &self
                .services
                .vendor
                .screen_record_configuration
                .screenshot_configuration;
            let path = self.remote.remote_screenshot(&self.udid, cfg.screenshot_type);
            if !self
                .bin
                .xcrun
                .simctl
                .io
                .screenshot(&self.udid, &path, cfg.screenshot_type, cfg.display, cfg.mask, context)
                .await?
            {
                return Ok(false);
            }
            self.pull_file(&path, dst, context).await
        })
    }
    fn start_video_recording<'a>(
        &'a self,
        path: &'a str,
        context: &'a VendorContext,
    ) -> VendorFuture<'a, marathon_apple::cmd::CommandSession> {
        Box::pin(async move {
            let cfg = &self.services.vendor.screen_record_configuration.video_configuration;
            self.bin
                .xcrun
                .simctl
                .io
                .record_video(&self.udid, path, cfg.codec, cfg.display, cfg.mask, context)
                .await
        })
    }
    fn shutdown<'a>(&'a self, context: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move { self.shutdown_device(context).await })
    }
    fn erase<'a>(&'a self, context: &'a VendorContext) -> VendorFuture<'a, bool> {
        Box::pin(async move { self.erase_device(context).await })
    }
}
impl Screenshottable for AppleSimulatorDevice {
    fn orientation(&self) -> VendorResult<Rotation> {
        Ok(Rotation::Rotation0)
    }
    fn screenshot<'a>(
        &'a self,
        timeout: Duration,
        cancellation: Arc<dyn CancellationSignal>,
    ) -> VendorFuture<'a, Option<RgbaFrame>> {
        Box::pin(async move {
            let context = VendorContext {
                cancellation,
                ..self.services.context.clone()
            };
            if matches!(self.transport, Transport::Ssh { .. }) {
                let Some(bytes) = self.remote_screenshot_bytes(&context).await? else {
                    return Ok(None);
                };
                return tokio::select! { biased;
                    reason = context.cancellation.cancelled() => Err(VendorError::Cancelled(reason)),
                    image = blocking(self.services.runtime.as_ref(), move || decode_screenshot(&bytes)) => image,
                };
            }
            let extension = format!(
                ".{}",
                self.services
                    .vendor
                    .screen_record_configuration
                    .screenshot_configuration
                    .screenshot_type
                    .value()
            );
            let file = blocking(self.services.runtime.as_ref(), move || {
                tempfile::Builder::new().suffix(&extension).tempfile().map_err(io_error)
            })
            .await?;
            let result = self.get_screenshot(timeout, file.path(), &context).await;
            blocking(self.services.runtime.as_ref(), move || {
                let image = match result {
                    Ok(true) => std::fs::read(file.path())
                        .map_err(io_error)
                        .and_then(|bytes| decode_screenshot(&bytes)),
                    Ok(false) => Ok(None),
                    Err(error) => Err(error),
                };
                // Kotlin ignores the Boolean result of File.delete in finally.
                let _ = file.close();
                image
            })
            .await
        })
    }
}
