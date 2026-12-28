use super::*;
use std::os::unix::process::ExitStatusExt;

#[test]
fn snapshot_parent_rejects_missing_layers_and_preserves_chain_order() {
    let mut image = ImageConfig {
        rootfs: ImageRootfs {
            diff_ids: Vec::new(),
        },
        config: None,
    };
    assert!(matches!(
        image.snapshot_parent(),
        Err(KatanaRuntimeError::ContainerdApi(message)) if message == "image has no layers"
    ));
    image.rootfs.diff_ids.push("sha256:base".into());
    assert_eq!(image.snapshot_parent().unwrap(), "sha256:base");
    image.rootfs.diff_ids.push("sha256:top".into());
    assert_eq!(
        image.snapshot_parent().unwrap(),
        format!(
            "sha256:{}",
            hex::encode(Sha256::digest(b"sha256:base sha256:top"))
        )
    );
}

#[test]
fn cleanup_accepts_missing_containerd_resources_only() {
    assert!(ignore_not_found(Status::not_found("no task")).is_ok());
    assert!(ignore_not_found(Status::permission_denied("cannot delete")).is_err());
}

#[tokio::test]
async fn force_kill_signals_only_the_shim_for_this_workload() {
    use tokio::io::AsyncReadExt;

    let bundle = tempfile::tempdir().unwrap();
    let binary = Path::new("/bin/sh").canonicalize().unwrap();
    let id = Uuid::new_v4().to_string();
    let mut shim = tokio::process::Command::new(&binary)
        .args([
            "-c",
            "printf r; read -r line",
            "shim",
            "-id",
            &id,
            "-namespace",
            NAMESPACE,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut ready = [0];
    tokio::time::timeout(
        Duration::from_secs(3),
        shim.stdout.take().unwrap().read_exact(&mut ready),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ready, *b"r");
    std::fs::write(
        bundle.path().join("shim.pid"),
        shim.id().unwrap().to_string(),
    )
    .unwrap();

    assert!(!kill_kata_shim(bundle.path(), NAMESPACE, "other-workload", &binary).unwrap());
    assert!(shim.try_wait().unwrap().is_none());
    assert!(kill_kata_shim(bundle.path(), NAMESPACE, &id, &binary).unwrap());
    let status = tokio::time::timeout(Duration::from_secs(3), shim.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.signal(), Some(nix::libc::SIGKILL));
}

#[tokio::test]
async fn kata_task_stdin_fifo_reads_eof_after_writers_close() {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let stdin = StdinFifo::for_runtime(KATA_RUNTIME).unwrap().unwrap();
    let output = output::TaskOutput::for_workload(Uuid::new_v4(), Path::new("/unused"));
    let request = create_task_request("workload", vec![], Some(&stdin), &output);
    assert_eq!(Path::new(&request.stdout), output.stdout());
    assert_eq!(Path::new(&request.stderr), output.stderr());
    assert!(!request.terminal);
    let mut input = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(&request.stdin)
        .unwrap();
    let shim_keeper = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(&request.stdin)
        .unwrap();
    let mut buffer = [0];
    assert_eq!(
        input.read(&mut buffer).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(stdin);
    assert_eq!(
        input.read(&mut buffer).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    assert!(close_stdin_request("workload", "").stdin);
    drop(shim_keeper);
    // A concurrent fork can briefly inherit a writer before exec closes it.
    let mut input = tokio::net::unix::pipe::Receiver::from_file(input).unwrap();
    let read = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::io::AsyncReadExt::read(&mut input, &mut buffer),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(read, 0);

    assert!(StdinFifo::for_runtime(RUNC_RUNTIME).unwrap().is_none());
    assert!(create_task_request("workload", vec![], None, &output)
        .stdin
        .is_empty());
}

#[derive(Clone, Default)]
struct IoOrderFixture(std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>);

use containerd_client::services::v1::StartResponse;
use containerd_client::tonic::codegen::{http, Body, BoxFuture, Bytes, Service, StdError};
use containerd_client::tonic::server::{Grpc, NamedService, UnaryService};
use containerd_client::tonic::Response;

impl NamedService for IoOrderFixture {
    const NAME: &'static str = "containerd.services.tasks.v1.Tasks";
}

impl<B> Service<http::Request<B>> for IoOrderFixture
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<StdError> + Send,
{
    type Response = http::Response<containerd_client::tonic::body::BoxBody>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let fixture = self.clone();
        Box::pin(async move {
            let response = match request.uri().path().rsplit('/').next() {
                Some("Start") => {
                    Grpc::new(containerd_client::tonic::codec::ProstCodec::<
                        StartResponse,
                        StartRequest,
                    >::default())
                    .unary(fixture, request)
                    .await
                }
                Some("CloseIO") => {
                    Grpc::new(containerd_client::tonic::codec::ProstCodec::<
                        (),
                        CloseIoRequest,
                    >::default())
                    .unary(fixture, request)
                    .await
                }
                _ => Status::unimplemented("unexpected RPC").to_http(),
            };
            Ok(response)
        })
    }
}

impl UnaryService<StartRequest> for IoOrderFixture {
    type Response = StartResponse;
    type Future = std::future::Ready<std::result::Result<Response<StartResponse>, Status>>;

    fn call(&mut self, request: Request<StartRequest>) -> Self::Future {
        assert_eq!(
            request
                .metadata()
                .get("containerd-namespace")
                .and_then(|value| value.to_str().ok()),
            Some(NAMESPACE)
        );
        let request = request.into_inner();
        assert_eq!(request.container_id, "workload");
        self.0
            .lock()
            .unwrap()
            .push(("Start".into(), request.exec_id));
        std::future::ready(Ok(Response::new(StartResponse { pid: 1 })))
    }
}

impl UnaryService<CloseIoRequest> for IoOrderFixture {
    type Response = ();
    type Future = std::future::Ready<std::result::Result<Response<()>, Status>>;

    fn call(&mut self, request: Request<CloseIoRequest>) -> Self::Future {
        assert_eq!(
            request
                .metadata()
                .get("containerd-namespace")
                .and_then(|value| value.to_str().ok()),
            Some(NAMESPACE)
        );
        let request = request.into_inner();
        assert_eq!(request.container_id, "workload");
        assert!(request.stdin);
        self.0
            .lock()
            .unwrap()
            .push(("CloseIO".into(), request.exec_id));
        std::future::ready(Err(Status::not_found("process already exited")))
    }
}

#[tokio::test]
async fn closes_stdin_after_start_for_init_and_exec_even_without_a_stdin_fifo() -> anyhow::Result<()>
{
    use containerd_client::tonic::transport::Server;
    use tokio_stream::wrappers::UnixListenerStream;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("containerd.sock");
    let fixture = IoOrderFixture::default();
    let stream = UnixListenerStream::new(tokio::net::UnixListener::bind(&path)?);
    let service = fixture.clone();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(service)
            .serve_with_incoming(stream)
            .await
    });

    let client = ContainerdClient::connect(&path.to_string_lossy(), NAMESPACE).await?;
    client.start_process("workload", "", None).await?;
    client
        .start_process("workload", "exec-1", StdinFifo::for_runtime(KATA_RUNTIME)?)
        .await?;

    assert_eq!(
        *fixture.0.lock().unwrap(),
        [
            ("Start".into(), "".into()),
            ("CloseIO".into(), "".into()),
            ("Start".into(), "exec-1".into()),
            ("CloseIO".into(), "exec-1".into())
        ],
    );
    server.abort();
    Ok(())
}
