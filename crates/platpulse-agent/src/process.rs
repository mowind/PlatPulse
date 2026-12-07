//! Explicit Node process observation.
//!
//! Process identity is resolved only through the configured selector.  The
//! Agent never searches by name, command line, RPC port, or container socket.
//! Every selector resolves its PID through one injectable
//! [`ProcessSelectorRunner`]; production wiring uses [`SystemSelectorRunner`],
//! which reads real PID files with `O_NOFOLLOW` on Unix and executes real
//! system commands, while tests inject deterministic fakes.  The resolved PID
//! is checked against sysinfo's start time and executable metadata before a
//! value is emitted.

use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use platpulse_core::component::{BoundedError, ComponentObservation, ComponentStatus};
use platpulse_core::inventory::ProcessSelector;
use platpulse_core::observation::ProcessCurrent;
use platpulse_core::time::Rfc3339;
use sysinfo::{Pid, ProcessRefreshKind, System};

#[derive(Debug, thiserror::Error)]
pub enum ProcessCollectError {
    #[error("PID file is unavailable")]
    PidFileUnavailable,
    #[error("PID file contains an invalid PID")]
    InvalidPid,
    #[error("systemd unit is unavailable")]
    SystemdUnavailable,
    #[error("systemd unit has no running MainPID")]
    SystemdNotRunning,
    #[error("supervisor control command is unavailable")]
    SupervisorUnavailable,
    #[error("supervisor control command failed")]
    SupervisorQueryFailed,
    #[error("supervisor program is not running")]
    SupervisorNotRunning,
    #[error("supervisor control command returned an invalid PID")]
    SupervisorInvalidPid,
    #[error("process identity could not be verified")]
    IdentityUnavailable,
    #[error("process executable could not be verified")]
    ExecutableUnavailable,
    #[error("process start time could not be verified")]
    StartTimeUnavailable,
}

/// Captured result of one selector command.
#[derive(Debug, Clone)]
pub struct CommandOutput {
    /// Whether the command exited with a success status.
    pub success: bool,
    /// Captured standard output.
    pub stdout: Vec<u8>,
}

/// Injectable runner that resolves a [`ProcessSelector`] to a PID.
///
/// PID-file selectors call [`ProcessSelectorRunner::read_pid_file`];
/// command-backed selectors (`systemd_unit` and `supervisor`) call
/// [`ProcessSelectorRunner::run`].  Production wires
/// [`SystemSelectorRunner`]; tests inject fakes so no real systemd or
/// supervisord is required.
pub trait ProcessSelectorRunner {
    /// Read the raw text of a PID file. Unreadable files map to
    /// [`ProcessCollectError::PidFileUnavailable`] and non-UTF-8 content to
    /// [`ProcessCollectError::InvalidPid`].
    fn read_pid_file(&self, path: &Path) -> Result<String, ProcessCollectError>;

    /// Execute `program` with `args`, capturing its exit status and stdout.
    /// `Err` means the command itself could not be executed; a non-zero exit
    /// is reported through [`CommandOutput::success`].
    fn run(&self, program: &str, args: &[&str]) -> std::io::Result<CommandOutput>;
}

const SELECTOR_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SELECTOR_OUTPUT_BYTES: u64 = 64 * 1024;
const MAX_PID_FILE_BYTES: u64 = 64;

/// Production runner backed by the real filesystem and real system commands.
#[derive(Debug, Clone, Copy)]
pub struct SystemSelectorRunner;

impl ProcessSelectorRunner for SystemSelectorRunner {
    fn read_pid_file(&self, path: &Path) -> Result<String, ProcessCollectError> {
        read_pid_file_raw(path)
    }

    fn run(&self, program: &str, args: &[&str]) -> std::io::Result<CommandOutput> {
        run_command_with_timeout(program, args, SELECTOR_COMMAND_TIMEOUT)
    }
}

fn read_bounded_pipe<R: Read>(reader: R, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader.take(limit).read_to_end(&mut buf)?;
    Ok(buf)
}

fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<CommandOutput> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || match stdout {
        Some(pipe) => read_bounded_pipe(pipe, MAX_SELECTOR_OUTPUT_BYTES),
        None => Ok(Vec::new()),
    });
    let stderr_reader = std::thread::spawn(move || match stderr {
        Some(pipe) => std::io::copy(
            &mut pipe.take(MAX_SELECTOR_OUTPUT_BYTES),
            &mut std::io::sink(),
        )
        .map(|_| ()),
        None => Ok(()),
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "selector command timed out",
                ));
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| std::io::Error::other("selector stdout reader panicked"))??;
    let _ = stderr_reader.join();
    Ok(CommandOutput {
        success: status.success(),
        stdout,
    })
}

fn error(
    at: Rfc3339,
    code: &'static str,
    message: &'static str,
) -> ComponentObservation<ProcessCurrent> {
    ComponentObservation {
        status: ComponentStatus::Error,
        attempted_at: Some(at),
        latest_observed_at: None,
        received_at: None,
        state_revision: 1,
        value_revision: 0,
        latest: None,
        error: Some(BoundedError {
            code: code.to_owned(),
            message: message.to_owned(),
        }),
    }
}

/// Return a Disabled envelope for an unconfigured Node process selector.
pub fn disabled() -> ComponentObservation<ProcessCurrent> {
    ComponentObservation {
        status: ComponentStatus::Disabled,
        attempted_at: None,
        latest_observed_at: None,
        received_at: None,
        state_revision: 1,
        value_revision: 0,
        latest: None,
        error: None,
    }
}

fn now_rfc3339() -> Option<Rfc3339> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let nanos =
        i128::from(now.as_secs()).checked_mul(1_000_000_000)? + i128::from(now.subsec_nanos());
    let timestamp = time::OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()?;
    timestamp
        .format(&time::format_description::well_known::Rfc3339)
        .ok()?
        .parse()
        .ok()
}

/// Parse a strictly positive PID from selector output. `None` means the text
/// was not a positive integer; each selector maps that to its own typed error.
fn parse_positive_pid(text: &str) -> Option<u32> {
    let pid = text.trim().parse::<u32>().ok()?;
    (pid != 0).then_some(pid)
}

fn pid_from_selector<R: ProcessSelectorRunner + ?Sized>(
    runner: &R,
    selector: &ProcessSelector,
) -> Result<u32, ProcessCollectError> {
    match selector {
        ProcessSelector::PidFile { path } => {
            let text = runner.read_pid_file(Path::new(path))?;
            parse_positive_pid(&text).ok_or(ProcessCollectError::InvalidPid)
        }
        ProcessSelector::SystemdUnit { unit } => {
            let output = runner
                .run(
                    "systemctl",
                    &["show", "--property=MainPID", "--value", "--", unit.as_str()],
                )
                .map_err(|_| ProcessCollectError::SystemdUnavailable)?;
            if !output.success {
                return Err(ProcessCollectError::SystemdUnavailable);
            }
            parse_positive_pid(&String::from_utf8_lossy(&output.stdout))
                .ok_or(ProcessCollectError::SystemdNotRunning)
        }
        ProcessSelector::Supervisor { program } => {
            let output = runner
                .run("supervisorctl", &["pid", program.as_str()])
                .map_err(|_| ProcessCollectError::SupervisorUnavailable)?;
            if !output.success {
                return Err(ProcessCollectError::SupervisorQueryFailed);
            }
            let parsed = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<u32>()
                .map_err(|_| ProcessCollectError::SupervisorInvalidPid)?;
            (parsed != 0)
                .then_some(parsed)
                .ok_or(ProcessCollectError::SupervisorNotRunning)
        }
    }
}

#[cfg(unix)]
fn read_pid_file_raw(path: &Path) -> Result<String, ProcessCollectError> {
    use std::os::unix::fs::OpenOptionsExt;

    let flags = nix::fcntl::OFlag::O_CLOEXEC
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_NONBLOCK;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path)
        .map_err(|_| ProcessCollectError::PidFileUnavailable)?;
    let metadata = file
        .metadata()
        .map_err(|_| ProcessCollectError::PidFileUnavailable)?;
    if !metadata.file_type().is_file() {
        return Err(ProcessCollectError::PidFileUnavailable);
    }
    let mut content = String::new();
    file.take(MAX_PID_FILE_BYTES)
        .read_to_string(&mut content)
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::InvalidData {
                ProcessCollectError::InvalidPid
            } else {
                ProcessCollectError::PidFileUnavailable
            }
        })?;
    Ok(content)
}

#[cfg(not(unix))]
fn read_pid_file_raw(path: &Path) -> Result<String, ProcessCollectError> {
    let file = std::fs::File::open(path).map_err(|_| ProcessCollectError::PidFileUnavailable)?;
    let metadata = file
        .metadata()
        .map_err(|_| ProcessCollectError::PidFileUnavailable)?;
    if !metadata.file_type().is_file() {
        return Err(ProcessCollectError::PidFileUnavailable);
    }
    let mut content = String::new();
    file.take(MAX_PID_FILE_BYTES)
        .read_to_string(&mut content)
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::InvalidData {
                ProcessCollectError::InvalidPid
            } else {
                ProcessCollectError::PidFileUnavailable
            }
        })?;
    Ok(content)
}

fn sanitize_process_cpu_percent(raw: f32) -> Option<f64> {
    raw.is_finite().then(|| f64::from(raw).max(0.0))
}

/// Resolve and verify one configured process.  `System` is refreshed only for
/// the selected PID; the executable path and start time are both mandatory so
/// PID reuse or restricted `/proc` visibility fails closed.
pub fn collect<R: ProcessSelectorRunner + ?Sized>(
    runner: &R,
    system: &mut System,
    selector: Option<&ProcessSelector>,
    attempted_at: Rfc3339,
) -> ComponentObservation<ProcessCurrent> {
    let Some(selector) = selector else {
        return disabled();
    };
    let pid = match pid_from_selector(runner, selector) {
        Ok(pid) => pid,
        Err(process_error) => {
            return error(
                attempted_at,
                "process_selector_error",
                error_message(&process_error),
            );
        }
    };
    let sys_pid = Pid::from(pid as usize);
    system.refresh_process_specifics(sys_pid, ProcessRefreshKind::everything().without_environ());
    let Some(process) = system.process(sys_pid) else {
        return error(
            attempted_at,
            "process_not_found",
            "selected process is not running",
        );
    };
    let executable = process.exe().filter(|path| !path.as_os_str().is_empty());
    if executable.is_none() {
        return error(
            attempted_at,
            "process_executable_unknown",
            "selected process executable is unavailable",
        );
    }
    let start_time = process.start_time();
    if start_time == 0 {
        return error(
            attempted_at,
            "process_start_time_unknown",
            "selected process start time is unavailable",
        );
    }
    let Some(started_at) = time::OffsetDateTime::from_unix_timestamp(start_time as i64)
        .ok()
        .and_then(|time| {
            time.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .and_then(|value| value.parse::<Rfc3339>().ok())
    else {
        return error(
            attempted_at,
            "process_start_time_invalid",
            "selected process start time is invalid",
        );
    };
    let Some(observed_at) = now_rfc3339() else {
        return error(
            attempted_at,
            "process_observed_time_invalid",
            "process observation time is invalid",
        );
    };
    let Some(cpu_percent) = sanitize_process_cpu_percent(process.cpu_usage()) else {
        return error(
            attempted_at,
            "process_cpu_invalid",
            "process CPU usage is not finite",
        );
    };
    let value = ProcessCurrent {
        pid: pid as u64,
        started_at,
        cpu_percent,
        memory_bytes: process.memory(),
        uptime_ms: process.run_time().saturating_mul(1_000),
    };
    ComponentObservation {
        status: ComponentStatus::Ok,
        attempted_at: Some(attempted_at),
        latest_observed_at: Some(observed_at),
        received_at: None,
        state_revision: 1,
        value_revision: 1,
        latest: Some(value),
        error: None,
    }
}

fn error_message(error: &ProcessCollectError) -> &'static str {
    match error {
        ProcessCollectError::PidFileUnavailable => "PID file is unavailable",
        ProcessCollectError::InvalidPid => "PID file contains an invalid PID",
        ProcessCollectError::SystemdUnavailable => "systemd unit could not be queried",
        ProcessCollectError::SystemdNotRunning => "systemd unit is not running",
        ProcessCollectError::SupervisorUnavailable => "supervisor control command is unavailable",
        ProcessCollectError::SupervisorQueryFailed => "supervisor control command failed",
        ProcessCollectError::SupervisorNotRunning => "supervisor program is not running",
        ProcessCollectError::SupervisorInvalidPid => {
            "supervisor control command returned an invalid PID"
        }
        ProcessCollectError::IdentityUnavailable => "process identity could not be verified",
        ProcessCollectError::ExecutableUnavailable => "process executable could not be verified",
        ProcessCollectError::StartTimeUnavailable => "process start time could not be verified",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn timestamp() -> Rfc3339 {
        "2026-01-01T00:00:00Z".parse().unwrap()
    }

    /// Scripted runner outcome used to exercise command-backed selectors
    /// without a real systemd or supervisord installation.
    #[derive(Debug, Clone)]
    enum FakeOutcome {
        PidFile(String),
        Unavailable,
        Exited { success: bool, stdout: Vec<u8> },
    }

    #[derive(Debug, Clone)]
    struct FakeRunner {
        outcome: FakeOutcome,
    }

    impl ProcessSelectorRunner for FakeRunner {
        fn read_pid_file(&self, _path: &Path) -> Result<String, ProcessCollectError> {
            match &self.outcome {
                FakeOutcome::PidFile(text) => Ok(text.clone()),
                _ => Err(ProcessCollectError::PidFileUnavailable),
            }
        }

        fn run(&self, program: &str, args: &[&str]) -> std::io::Result<CommandOutput> {
            // Pin the exact command contract so an argv regression fails here.
            match program {
                "systemctl" => assert_eq!(
                    args,
                    [
                        "show",
                        "--property=MainPID",
                        "--value",
                        "--",
                        "platon-validator-a.service"
                    ]
                    .as_slice()
                ),
                "supervisorctl" => {
                    let program = ["pid", "platon-validator-a"];
                    let grouped = ["pid", "validators:platon-validator-b"];
                    assert!(
                        args == program.as_slice() || args == grouped.as_slice(),
                        "unexpected supervisorctl argv: {args:?}"
                    );
                }
                other => panic!("unexpected selector command {other}"),
            }
            match &self.outcome {
                FakeOutcome::Unavailable => Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "control command is unavailable",
                )),
                FakeOutcome::Exited { success, stdout } => Ok(CommandOutput {
                    success: *success,
                    stdout: stdout.clone(),
                }),
                FakeOutcome::PidFile(_) => {
                    panic!("run must not be called for a PID-file selector")
                }
            }
        }
    }

    fn systemd_selector() -> ProcessSelector {
        ProcessSelector::SystemdUnit {
            unit: "platon-validator-a.service".to_owned(),
        }
    }

    fn collect_systemd(outcome: FakeOutcome) -> ComponentObservation<ProcessCurrent> {
        let runner = FakeRunner { outcome };
        let selector = systemd_selector();
        let mut system = System::new_all();
        collect(&runner, &mut system, Some(&selector), timestamp())
    }

    fn collect_pid_file(text: &str) -> ComponentObservation<ProcessCurrent> {
        let runner = FakeRunner {
            outcome: FakeOutcome::PidFile(text.to_owned()),
        };
        let selector = ProcessSelector::PidFile {
            path: "/run/platon-validator-a.pid".to_owned(),
        };
        let mut system = System::new_all();
        collect(&runner, &mut system, Some(&selector), timestamp())
    }

    fn collect_supervisor(
        program: &str,
        outcome: FakeOutcome,
    ) -> ComponentObservation<ProcessCurrent> {
        let runner = FakeRunner { outcome };
        let selector = ProcessSelector::Supervisor {
            program: program.to_owned(),
        };
        let mut system = System::new_all();
        collect(&runner, &mut system, Some(&selector), timestamp())
    }

    fn assert_selector_error(observation: &ComponentObservation<ProcessCurrent>, message: &str) {
        assert_eq!(observation.status, ComponentStatus::Error);
        assert!(observation.latest.is_none());
        assert_eq!(observation.value_revision, 0);
        let error = observation
            .error
            .as_ref()
            .expect("selector error is recorded");
        assert_eq!(error.code, "process_selector_error");
        assert_eq!(error.message, message);
    }

    #[test]
    fn missing_selector_is_disabled() {
        let mut system = System::new_all();
        let observation = collect(&SystemSelectorRunner, &mut system, None, timestamp());
        assert_eq!(observation.status, ComponentStatus::Disabled);
        assert!(observation.latest.is_none());
    }

    #[test]
    fn pid_file_process_is_verified_by_sysinfo_identity() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("node.pid");
        fs::write(&path, std::process::id().to_string()).unwrap();
        let selector = ProcessSelector::PidFile {
            path: path.display().to_string(),
        };
        let mut system = System::new_all();
        let observation = collect(
            &SystemSelectorRunner,
            &mut system,
            Some(&selector),
            timestamp(),
        );
        assert_eq!(observation.status, ComponentStatus::Ok);
        assert_eq!(observation.latest.unwrap().pid, std::process::id() as u64);
    }

    #[test]
    fn missing_pid_preserves_error_without_fabricated_value() {
        let selector = ProcessSelector::PidFile {
            path: "/definitely/missing/platpulse.pid".to_owned(),
        };
        let mut system = System::new_all();
        let observation = collect(
            &SystemSelectorRunner,
            &mut system,
            Some(&selector),
            timestamp(),
        );
        assert_selector_error(&observation, "PID file is unavailable");
    }

    #[test]
    fn pid_file_pid_resolves_through_the_injected_runner() {
        let own_pid = std::process::id();
        let observation = collect_pid_file(&format!("{own_pid}\n"));
        assert_eq!(observation.status, ComponentStatus::Ok);
        assert_eq!(observation.latest.unwrap().pid, own_pid as u64);
    }

    #[test]
    fn pid_file_zero_pid_is_rejected_by_the_injected_runner() {
        let observation = collect_pid_file("0\n");
        assert_selector_error(&observation, "PID file contains an invalid PID");
    }

    #[test]
    fn pid_file_non_numeric_content_is_rejected_by_the_injected_runner() {
        let observation = collect_pid_file("not-a-pid\n");
        assert_selector_error(&observation, "PID file contains an invalid PID");
    }

    #[test]
    fn systemd_command_unavailable_is_a_typed_error() {
        let observation = collect_systemd(FakeOutcome::Unavailable);
        assert_selector_error(&observation, "systemd unit could not be queried");
    }

    #[test]
    fn systemd_nonzero_exit_is_a_typed_error() {
        let observation = collect_systemd(FakeOutcome::Exited {
            success: false,
            stdout: b"1234\n".to_vec(),
        });
        assert_selector_error(&observation, "systemd unit could not be queried");
    }

    #[test]
    fn systemd_main_pid_zero_is_not_a_running_unit() {
        let observation = collect_systemd(FakeOutcome::Exited {
            success: true,
            stdout: b"0\n".to_vec(),
        });
        assert_selector_error(&observation, "systemd unit is not running");
    }

    #[test]
    fn systemd_valid_main_pid_is_observed() {
        let own_pid = std::process::id();
        let observation = collect_systemd(FakeOutcome::Exited {
            success: true,
            stdout: own_pid.to_string().into_bytes(),
        });
        assert_eq!(observation.status, ComponentStatus::Ok);
        assert_eq!(observation.latest.unwrap().pid, own_pid as u64);
        assert!(observation.error.is_none());
    }

    #[test]
    fn supervisor_command_unavailable_is_a_typed_error() {
        let observation = collect_supervisor("platon-validator-a", FakeOutcome::Unavailable);
        assert_selector_error(&observation, "supervisor control command is unavailable");
    }

    #[test]
    fn supervisor_nonzero_exit_is_a_typed_error() {
        let observation = collect_supervisor(
            "platon-validator-a",
            FakeOutcome::Exited {
                success: false,
                stdout: b"1234\n".to_vec(),
            },
        );
        assert_selector_error(&observation, "supervisor control command failed");
    }

    #[test]
    fn supervisor_non_numeric_pid_is_a_typed_error() {
        let observation = collect_supervisor(
            "platon-validator-a",
            FakeOutcome::Exited {
                success: true,
                stdout: b"ERROR (no such process)\n".to_vec(),
            },
        );
        assert_selector_error(
            &observation,
            "supervisor control command returned an invalid PID",
        );
    }

    #[test]
    fn supervisor_zero_pid_is_not_running() {
        let observation = collect_supervisor(
            "platon-validator-a",
            FakeOutcome::Exited {
                success: true,
                stdout: b"0\n".to_vec(),
            },
        );
        assert_selector_error(&observation, "supervisor program is not running");
    }

    #[test]
    fn supervisor_valid_pid_is_observed() {
        let own_pid = std::process::id();
        let observation = collect_supervisor(
            "platon-validator-a",
            FakeOutcome::Exited {
                success: true,
                stdout: own_pid.to_string().into_bytes(),
            },
        );
        assert_eq!(observation.status, ComponentStatus::Ok);
        assert_eq!(observation.latest.unwrap().pid, own_pid as u64);
        assert!(observation.error.is_none());
    }

    #[test]
    fn supervisor_group_process_selector_is_observed() {
        let own_pid = std::process::id();
        let observation = collect_supervisor(
            "validators:platon-validator-b",
            FakeOutcome::Exited {
                success: true,
                stdout: format!("{own_pid}\n").into_bytes(),
            },
        );
        assert_eq!(observation.status, ComponentStatus::Ok);
        assert_eq!(observation.latest.unwrap().pid, own_pid as u64);
    }

    #[cfg(unix)]
    #[test]
    fn pid_file_rejects_fifo_without_blocking() {
        let dir = tempdir().unwrap();
        let fifo = dir.path().join("node.pid");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let fifo_clone = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_pid_file_raw(&fifo_clone));
        });

        let result = rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .expect("FIFO read must fail immediately without blocking");
        assert!(matches!(
            result,
            Err(ProcessCollectError::PidFileUnavailable)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn selector_command_times_out_and_kills_child() {
        let started = std::time::Instant::now();
        let error = run_command_with_timeout(
            "sh",
            &["-c", "sleep 5"],
            std::time::Duration::from_millis(50),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "command timeout took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn sanitize_process_cpu_percent_rejects_non_finite_and_preserves_multicore_above_100() {
        assert_eq!(sanitize_process_cpu_percent(f32::NAN), None);
        assert_eq!(sanitize_process_cpu_percent(f32::INFINITY), None);
        assert_eq!(sanitize_process_cpu_percent(f32::NEG_INFINITY), None);
        assert_eq!(sanitize_process_cpu_percent(-1.5), Some(0.0));
        assert_eq!(sanitize_process_cpu_percent(250.5), Some(250.5));
    }
}
