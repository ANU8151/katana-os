use std::path::Path;

use containerd_client::services::v1::{
    DeleteProcessRequest, ExecProcessRequest, GetContainerRequest, WaitRequest,
};
use nix::sys::stat::Mode;
use tokio::net::unix::pipe::{OpenOptions, Receiver, Sender};
use tokio::sync::oneshot;

use super::*;

pub struct TaskExec {
    pub stdout: Receiver,
    pub stderr: Receiver,
    pub exit: oneshot::Receiver<Result<i32>>,
}

fn output_fifo(path: &Path) -> Result<(Receiver, Sender)> {
    nix::unistd::mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR).map_err(io::Error::from)?;
    let reader = OpenOptions::new().open_receiver(path)?;
    // Until the shim connects its writer, a read would otherwise report EOF.
    let writer = OpenOptions::new().open_sender(path)?;
    Ok((reader, writer))
}

fn exec_request(
    container: Container,
    exec_id: &str,
    args: &[String],
    stdin: Option<&StdinFifo>,
    stdout: &Path,
    stderr: &Path,
) -> Result<ExecProcessRequest> {
    let spec = container
        .spec
        .ok_or_else(|| KatanaRuntimeError::ContainerdApi("container has no OCI spec".into()))?;
    let mut spec: serde_json::Value = serde_json::from_slice(&spec.value)
        .map_err(|error| KatanaRuntimeError::Serialization(error.to_string()))?;
    let mut process = spec
        .get_mut("process")
        .filter(|process| process.is_object())
        .ok_or_else(|| KatanaRuntimeError::ContainerdApi("OCI spec has no process".into()))?
        .take();
    process["args"] = serde_json::json!(args);
    process["terminal"] = false.into();
    let value = serde_json::to_vec(&process)
        .map_err(|error| KatanaRuntimeError::Serialization(error.to_string()))?;
    Ok(ExecProcessRequest {
        container_id: container.id,
        exec_id: exec_id.into(),
        stdin: stdin.map(|io| io.path.clone()).unwrap_or_default(),
        stdout: stdout.to_string_lossy().into_owned(),
        stderr: stderr.to_string_lossy().into_owned(),
        terminal: false,
        spec: Some(Any {
            type_url: "types.containerd.io/opencontainers/runtime-spec/1/Process".into(),
            value,
        }),
    })
}

impl ContainerdClient {
    /// Start a non-interactive exec with separate stdout, stderr, and exit status.
    pub(crate) async fn exec_task(&self, id: &str, args: &[String]) -> Result<TaskExec> {
        let container = ContainersClient::new(self.channel.clone())
            .get(self.with_ns(GetContainerRequest { id: id.into() })?)
            .await
            .map_err(|error| {
                KatanaRuntimeError::ContainerdApi(format!("get container {id}: {error}"))
            })?
            .into_inner()
            .container
            .ok_or_else(|| KatanaRuntimeError::ContainerdApi(format!("container {id} missing")))?;

        let dir = tempfile::Builder::new().prefix("katana-exec-").tempdir()?;
        let out_path = dir.path().join("stdout");
        let err_path = dir.path().join("stderr");
        let (stdout, out_writer) = output_fifo(&out_path)?;
        let (stderr, err_writer) = output_fifo(&err_path)?;
        let stdin = StdinFifo::for_runtime(
            container
                .runtime
                .as_ref()
                .map_or("", |runtime| runtime.name.as_str()),
        )?;
        let exec_id = Uuid::new_v4().to_string();
        let request = self.with_ns(exec_request(
            container,
            &exec_id,
            args,
            stdin.as_ref(),
            &out_path,
            &err_path,
        )?)?;
        let mut tasks = TasksClient::new(self.channel.clone());
        let wait = self.with_ns(WaitRequest {
            container_id: id.into(),
            exec_id: exec_id.clone(),
        })?;
        let delete = self.with_ns(DeleteProcessRequest {
            container_id: id.into(),
            exec_id: exec_id.clone(),
        })?;
        let kill = self.with_ns(KillRequest {
            container_id: id.into(),
            exec_id: exec_id.clone(),
            signal: 9,
            all: false,
        })?;
        let (mut exit_tx, exit) = oneshot::channel();

        let client = self.clone();
        let container_id = id.to_owned();
        tokio::spawn(async move {
            let result = async {
                tasks.exec(request).await?;
                client.start_process(&container_id, &exec_id, stdin).await?;
                tokio::select! {
                    result = tasks.wait(wait) => result.map(|response| response.into_inner().exit_status as i32),
                    _ = exit_tx.closed() => Err(Status::cancelled("exec stream closed")),
                }
            }.await;
            drop((out_writer, err_writer));
            let cleanup = async {
                if result.is_err() {
                    let _ = tasks.kill(kill).await;
                }
                let _ = tasks.delete_process(delete).await;
            };
            let _ = tokio::time::timeout(Duration::from_secs(5), cleanup).await;
            drop(dir);
            let _ = exit_tx.send(result.map_err(|error| {
                KatanaRuntimeError::ContainerdApi(format!("exec process: {error}"))
            }));
        });

        Ok(TaskExec {
            stdout,
            stderr,
            exit,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_inherits_process_env_and_sets_up_non_terminal_stdin() -> anyhow::Result<()> {
        let container = Container {
            id: "workload".into(),
            runtime: Some(container::Runtime { name: KATA_RUNTIME.into(), options: None }),
            spec: Some(Any {
                type_url: OCI_SPEC_TYPE_URL.into(),
                value: br#"{"process":{"env":["PATH=/opt/java/openjdk/bin:/bin","JAVA_HOME=/opt/java/openjdk"],"user":{"uid":1000,"gid":1000},"args":["java"],"cwd":"/data","terminal":true}}"#.to_vec(),
            }),
            ..Default::default()
        };
        let stdin = StdinFifo::for_runtime(KATA_RUNTIME)?
            .ok_or_else(|| anyhow::anyhow!("missing Kata stdin FIFO"))?;
        let exec = exec_request(
            container,
            "exec",
            &["printenv".into()],
            Some(&stdin),
            Path::new("/tmp/out"),
            Path::new("/tmp/err"),
        )?;
        assert!(!exec.terminal);
        assert_eq!(exec.stdin, stdin.path);
        assert!(close_stdin_request(&exec.container_id, &exec.exec_id).stdin);
        let spec = exec
            .spec
            .ok_or_else(|| anyhow::anyhow!("missing exec process spec"))?;
        let process: serde_json::Value = serde_json::from_slice(&spec.value)?;
        assert_eq!(process["args"], serde_json::json!(["printenv"]));
        assert_eq!(
            process["env"],
            serde_json::json!([
                "PATH=/opt/java/openjdk/bin:/bin",
                "JAVA_HOME=/opt/java/openjdk"
            ])
        );
        assert_eq!(process["user"]["uid"], 1000);
        assert_eq!(process["cwd"], "/data");
        Ok(())
    }
}
