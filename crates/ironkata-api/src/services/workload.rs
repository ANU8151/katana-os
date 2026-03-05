use std::pin::Pin;

use tokio_stream::Stream;
use tonic::{Request, Response, Status};

use ironkata_proto::workload::workload_service_server::WorkloadService;
use ironkata_proto::workload::*;

type WorkloadStatsStream = Pin<Box<dyn Stream<Item = Result<WorkloadStatsEvent, Status>> + Send>>;
type ExecStream = Pin<Box<dyn Stream<Item = Result<ExecEvent, Status>> + Send>>;

pub struct WorkloadServiceImpl;

#[tonic::async_trait]
impl WorkloadService for WorkloadServiceImpl {
    async fn create_workload(
        &self,
        _req: Request<CreateWorkloadRequest>,
    ) -> Result<Response<CreateWorkloadResponse>, Status> {
        Err(Status::unimplemented("create_workload coming in part 5"))
    }

    async fn list_workloads(
        &self,
        _req: Request<ListWorkloadsRequest>,
    ) -> Result<Response<ListWorkloadsResponse>, Status> {
        Ok(Response::new(ListWorkloadsResponse {
            workloads: Vec::new(),
        }))
    }

    async fn delete_workload(
        &self,
        _req: Request<DeleteWorkloadRequest>,
    ) -> Result<Response<DeleteWorkloadResponse>, Status> {
        Err(Status::unimplemented("delete_workload coming in part 5"))
    }

    type GetWorkloadStatsStream = WorkloadStatsStream;

    async fn get_workload_stats(
        &self,
        _req: Request<WorkloadStatsRequest>,
    ) -> Result<Response<Self::GetWorkloadStatsStream>, Status> {
        Err(Status::unimplemented(
            "workload_stats streaming coming in part 5",
        ))
    }

    type ExecInWorkloadStream = ExecStream;

    async fn exec_in_workload(
        &self,
        _req: Request<ExecRequest>,
    ) -> Result<Response<Self::ExecInWorkloadStream>, Status> {
        Err(Status::unimplemented(
            "exec_in_workload coming in part 5",
        ))
    }
}
