use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use katana_proto::workload::{
    workload_service_server::{WorkloadService, WorkloadServiceServer},
    CompareWorkloadRequest, CompareWorkloadResponse, CreateWorkloadRequest, CreateWorkloadResponse,
    DeleteWorkloadRequest, DeleteWorkloadResponse, ExecEvent, ExecRequest, GetWorkloadRequest,
    ListWorkloadsRequest, ListWorkloadsResponse, WorkloadInfo, WorkloadLogEntry,
    WorkloadLogsRequest, WorkloadStatsEvent, WorkloadStatsRequest,
};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{transport::Server, Request, Response, Status};

const APP_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const OTHER_ID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

#[derive(Debug, PartialEq)]
enum Call {
    List(String),
    Exec(String),
    Stats(String),
    Delete(String),
    Logs(WorkloadLogsRequest),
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
            ip: if id == APP_ID {
                "10.100.0.2".into()
            } else {
                String::new()
            },
            vsock_cid: (id == APP_ID).then_some(42),
            age_seconds: (id == APP_ID).then_some(17),
            ..Default::default()
        })
        .collect();
        self.calls.lock().unwrap().push(Call::List(tenant));
        Ok(Response::new(ListWorkloadsResponse { workloads }))
    }

    async fn get_workload(
        &self,
        _: Request<GetWorkloadRequest>,
    ) -> Result<Response<WorkloadInfo>, Status> {
        Err(Status::unimplemented("get workload"))
    }

    async fn compare_workload(
        &self,
        _request: Request<CompareWorkloadRequest>,
    ) -> Result<Response<CompareWorkloadResponse>, Status> {
        Err(Status::unimplemented(
            "not needed for workload lookup tests",
        ))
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

    type GetWorkloadLogsStream = tokio_stream::Once<Result<WorkloadLogEntry, Status>>;

    async fn get_workload_logs(
        &self,
        request: Request<WorkloadLogsRequest>,
    ) -> Result<Response<Self::GetWorkloadLogsStream>, Status> {
        let request = request.into_inner();
        let timestamp = if request.timestamps {
            "2026-12-08T16:38:58.231Z"
        } else {
            ""
        };
        self.calls.lock().unwrap().push(Call::Logs(request));
        Ok(Response::new(tokio_stream::once(Ok(WorkloadLogEntry {
            timestamp: timestamp.into(),
            stream: "stderr".into(),
            message: "container exited".into(),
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
            assert!(
                result.contains(" IP ") && result.contains("10.100.0.2"),
                "{result}"
            );
            assert!(result.contains(" ID "), "{result}");
            assert!(result.contains(APP_ID), "{result}");
            assert!(result.contains("42") && result.contains("17s"), "{result}");
            continue;
        }
        let entries: serde_json::Value = if format == "json" {
            serde_json::from_str(&result).unwrap()
        } else {
            serde_yaml::from_str(&result).unwrap()
        };
        assert_eq!(entries[0]["name"], "app");
        assert_eq!(entries[0]["id"], APP_ID);
        assert_eq!(entries[0]["ip"], "10.100.0.2");
        assert_eq!(entries[1]["ip"], "");
        assert_eq!(entries[0]["vsock_cid"], "42");
        assert_eq!(entries[0]["age"], "17s");
    }

    assert_eq!(
        stdout(run_cli(&endpoint, &["workload", "logs", "--tenant", "demo", "app"]).await),
        "stderr container exited\n"
    );
    assert_eq!(
        stdout(
            run_cli(
                &endpoint,
                &[
                    "workload",
                    "logs",
                    "--tenant",
                    "demo",
                    APP_ID,
                    "--tail",
                    "0",
                    "-f",
                    "--timestamps"
                ]
            )
            .await
        ),
        "2026-12-08T16:38:58.231Z stderr container exited\n"
    );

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
            Call::Logs(WorkloadLogsRequest {
                tenant: "demo".into(),
                workload_name: "app".into(),
                ..Default::default()
            }),
            Call::Logs(WorkloadLogsRequest {
                tenant: "demo".into(),
                workload_name: APP_ID.into(),
                tail: Some(0),
                follow: true,
                timestamps: true,
            }),
        ]
    );
    shutdown.send(()).unwrap();
    server.await.unwrap().unwrap();
}
