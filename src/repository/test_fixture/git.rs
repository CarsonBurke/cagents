//! Git commands and canned process outcomes for repository tests.

use crate::repository::{
    CancellationToken, CommandSpec, Oid, ProcessExecutor, ProcessFailure, ProcessFailureKind,
    ProcessOutput, RepoPath, RepositoryService, StreamControl, StreamedProcessOutput,
    SystemProcessExecutor,
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub struct FakeExecutor {
    pub commands: Mutex<Vec<CommandSpec>>,
    outputs: Mutex<Vec<Result<ProcessOutput, ProcessFailure>>>,
}

impl FakeExecutor {
    pub fn with_outputs(outputs: Vec<Result<ProcessOutput, ProcessFailure>>) -> Self {
        Self {
            commands: Mutex::new(Vec::new()),
            outputs: Mutex::new(outputs.into_iter().rev().collect()),
        }
    }
}

impl ProcessExecutor for FakeExecutor {
    fn execute(
        &self,
        command: &CommandSpec,
        _cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.commands.lock().unwrap().push(command.clone());
        self.outputs.lock().unwrap().pop().unwrap()
    }

    fn supports_concurrent_reads(&self) -> bool {
        false
    }
}

pub fn success(stdout: &[u8]) -> Result<ProcessOutput, ProcessFailure> {
    Ok(ProcessOutput {
        exit_code: Some(0),
        signal: None,
        success: true,
        stdout: stdout.to_vec(),
        stderr: Vec::new(),
    })
}

pub fn oid(seed: u8) -> Oid {
    Oid::parse(format!("{:02x}", seed).repeat(20)).unwrap()
}

pub fn path(value: &str) -> RepoPath {
    RepoPath::parse(value).unwrap()
}

pub fn fake_service(
    outputs: Vec<Result<ProcessOutput, ProcessFailure>>,
) -> RepositoryService<FakeExecutor> {
    RepositoryService::new("git", Arc::new(FakeExecutor::with_outputs(outputs)))
}

pub fn exit(code: i32, stdout: &[u8]) -> Result<ProcessOutput, ProcessFailure> {
    Ok(ProcessOutput {
        exit_code: Some(code),
        signal: None,
        success: code == 0,
        stdout: stdout.to_vec(),
        stderr: Vec::new(),
    })
}

pub fn launched_failure(stdout: &[u8]) -> ProcessFailure {
    ProcessFailure {
        kind: ProcessFailureKind::Cancelled,
        program: "git".into(),
        exit_code: None,
        signal: None,
        stdout: stdout.to_vec(),
        stderr: b"cancelled".to_vec(),
        message: "cancelled".into(),
        started: true,
    }
}

pub fn unstarted_failure() -> ProcessFailure {
    ProcessFailure {
        kind: ProcessFailureKind::Spawn,
        program: "git".into(),
        exit_code: None,
        signal: None,
        stdout: Vec::new(),
        stderr: Vec::new(),
        message: "no such file".into(),
        started: false,
    }
}

pub struct IsolatedExecutor;

impl IsolatedExecutor {
    fn isolated(command: &CommandSpec) -> CommandSpec {
        command
            .clone()
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Cagents Contract")
            .env("GIT_AUTHOR_EMAIL", "contract@example.invalid")
            .env("GIT_COMMITTER_NAME", "Cagents Contract")
            .env("GIT_COMMITTER_EMAIL", "contract@example.invalid")
    }
}

impl ProcessExecutor for IsolatedExecutor {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        SystemProcessExecutor.execute(&Self::isolated(command), cancellation)
    }

    fn execute_streaming_stdout(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
        on_stdout: &mut dyn FnMut(&[u8]) -> StreamControl,
    ) -> Result<StreamedProcessOutput, ProcessFailure> {
        SystemProcessExecutor.execute_streaming_stdout(
            &Self::isolated(command),
            cancellation,
            on_stdout,
        )
    }
}

pub fn service() -> RepositoryService<IsolatedExecutor> {
    RepositoryService::new("git", Arc::new(IsolatedExecutor))
}

pub fn git(directory: &Path, arguments: &[&str]) {
    let service = service();
    service
        .run_checked(
            &service.git_read(directory, arguments.iter().copied()),
            &CancellationToken::new(),
        )
        .expect("Git fixture command succeeds");
}

pub fn git_output(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let service = service();
    service
        .run_checked(
            &service.git_read(directory, arguments.iter().copied()),
            &CancellationToken::new(),
        )
        .expect("Git fixture read succeeds")
        .stdout
}
