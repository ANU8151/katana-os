use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use katana_proto::workload::{
    workload_service_server::{WorkloadService, WorkloadServiceServer},
    CreateWorkloadRequest, CreateWorkloadResponse, DeleteWorkloadRequest, DeleteWorkloadResponse,
    ExecEvent, ExecRequest, ListWorkloadsRequest, ListWorkloadsResponse, WorkloadInfo,
    WorkloadStatsEvent, WorkloadStatsRequest,
};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{transport::Server, Request, Response, Status};

const APP_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const OTHER_ID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

#[derive(Debug, PartialEq, Eq)]
enum Call {
    List(String),
    Exec(String),
    Stats(String),
    Delete(String),
}

#[derive(Default)]
struct WorkloadApi {
    calls: Arc<Mutex<Vec<Call>>>,
}

#[tonic::async_trait]
impl WorkloadService for WorkloadApi {
    async fn create_workload(
        &self,
        _: Request<CreateWorkloadRequest>,
    ) -> Result<Response<CreateWorkloadResponse>, Status> {
        Err(Status::unimplemented("create workload"))
    }

    async fn list_workloads(
        &self,
        request: Request<ListWorkloadsRequest>,
    ) -> Result<Response<ListWorkloadsResponse>, Status> {
        let tenant = request.into_inner().tenant;
        let workloads = [
            (APP_ID, "app", "demo"),
            (OTHER_ID, "app", "other"),
            ("legacy-id", "worker", "demo"),
            ("another-id", "legacy-id", "demo"),
        ]
        .into_iter()
        .filter(|(_, _, owner)| tenant.is_empty() || *owner == tenant)
        .map(|(id, name, tenant)| WorkloadInfo {
            workload_id: id.into(),
            name: name.into(),
            tenant: tenant.into(),
            ..Default::default()
        })
        .collect();
        self.calls.lock().unwrap().push(Call::List(tenant));
        Ok(Response::new(ListWorkloadsResponse { workloads }))
    }

    async fn delete_workload(
        &self,
        request: Request<DeleteWorkloadRequest>,
    ) -> Result<Response<DeleteWorkloadResponse>, Status> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Delete(request.into_inner().workload_id));
        Ok(Response::new(DeleteWorkloadResponse {}))
    }

    type GetWorkloadStatsStream = tokio_stream::Empty<Result<WorkloadStatsEvent, Status>>;

    async fn get_workload_stats(
        &self,
        request: Request<WorkloadStatsRequest>,
    ) -> Result<Response<Self::GetWorkloadStatsStream>, Status> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Stats(request.into_inner().workload_id));
        Ok(Response::new(tokio_stream::empty()))
    }

    type ExecInWorkloadStream = tokio_stream::Once<Result<ExecEvent, Status>>;

    async fn exec_in_workload(
        &self,
        request: Request<ExecRequest>,
    ) -> Result<Response<Self::ExecInWorkloadStream>, Status> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Exec(request.into_inner().workload_id));
        Ok(Response::new(tokio_stream::once(Ok(ExecEvent {
            exited: true,
            ..Default::default()
        }))))
    }
}

async fn run_cli(endpoint: &str, args: &[&str]) -> Output {
    tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(env!("CARGO_BIN_EXE_katanactl"))
            .env_remove("IKATA_CONFIG")
            .args(["--node", endpoint])
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("CLI timed out")
    .expect("run katanactl")
}

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn workload_commands_resolve_targets_and_list_ids() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let api = WorkloadApi::default();
    let calls = api.calls.clone();
    let (shutdown, done) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(
        Server::builder()
            .add_service(WorkloadServiceServer::new(api))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                let _ = done.await;
            }),
    );

    for args in [
        &["workload", "exec", "app", "--tenant", "demo", "--", "true"][..],
        &["workload", "stats", "worker"],
        &["workload", "delete", "app", "--tenant", "other", "--force"],
        &["workload", "exec", APP_ID, "--", "true"],
        &[
            "workload",
            "exec",
            "legacy-id",
            "--tenant",
            "demo",
            "--",
            "true",
        ],
    ] {
        stdout(run_cli(&endpoint, args).await);
    }

    for (args, expected) in [
        (
            &["workload", "exec", "app", "--", "true"][..],
            "workload name 'app' is ambiguous; specify --tenant or use a workload ID",
        ),
        (
            &["workload", "stats", "missing", "--tenant", "demo"],
            "workload 'missing' not found in tenant 'demo'",
        ),
    ] {
        let output = run_cli(&endpoint, args).await;
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(expected), "{error}");
    }

    for format in ["json", "yaml", "table"] {
        let result = stdout(
            run_cli(
                &endpoint,
                &["--format", format, "workload", "list", "--tenant", "demo"],
            )
            .await,
        );
        if format == "table" {
            assert!(result.contains(" ID "), "{result}");
            assert!(result.contains(APP_ID), "{result}");
            continue;
        }
        let entries: serde_json::Value = if format == "json" {
            serde_json::from_str(&result).unwrap()
        } else {
            serde_yaml::from_str(&result).unwrap()
        };
        assert_eq!(entries[0]["name"], "app");
        assert_eq!(entries[0]["id"], APP_ID);
    }

    assert_eq!(
        *calls.lock().unwrap(),
        [
            Call::List("demo".into()),
            Call::Exec(APP_ID.into()),
            Call::List(String::new()),
            Call::Stats("legacy-id".into()),
            Call::List("other".into()),
            Call::Delete(OTHER_ID.into()),
            Call::Exec(APP_ID.into()),
            Call::List("demo".into()),
            Call::Exec("legacy-id".into()),
            Call::List(String::new()),
            Call::List("demo".into()),
            Call::List("demo".into()),
            Call::List("demo".into()),
            Call::List("demo".into()),
        ]
    );
    shutdown.send(()).unwrap();
    server.await.unwrap().unwrap();
}
