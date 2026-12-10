//! Per-job D-Bus object (bridge).
//!
//! Mirrors systemd's `org.freedesktop.systemd1.Job` interface.  The mirror
//! only keeps running jobs; completed jobs are removed and their object is
//! unregistered by the event loop.

use std::sync::Arc;

use zbus::interface;
use zbus::OwnedObjectPath;

use super::manager::{unit_object_path, JobError, JobInfoTuple};
use super::BridgeContext;

pub struct JobObject {
    pub ctx: Arc<BridgeContext>,
    pub job_id: u64,
}

impl JobObject {
    fn info(&self) -> Option<sysa::proto::JobInfo> {
        self.ctx
            .mirror
            .read()
            .running_jobs()
            .iter()
            .find(|job| job.job_id == self.job_id)
            .cloned()
    }
}

#[interface(name = "org.freedesktop.systemd1.Job")]
impl JobObject {
    #[zbus(property)]
    fn id(&self) -> u32 {
        self.job_id as u32
    }

    #[zbus(property)]
    fn unit(&self) -> (String, OwnedObjectPath) {
        let Some(job) = self.info() else {
            return (String::new(), OwnedObjectPath::try_from("/").unwrap());
        };
        (job.unit_name.clone(), unit_object_path(&job.unit_name))
    }

    #[zbus(property)]
    fn job_type(&self) -> String {
        self.info().map(|job| job.job_type).unwrap_or_default()
    }

    #[zbus(property)]
    fn state(&self) -> String {
        self.info()
            .map(|job| job.status)
            .unwrap_or_else(|| "running".to_string())
    }

    #[zbus(property)]
    fn activation_details(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Cancel this job (systemd `Job.Cancel`).
    async fn cancel(&self) -> Result<(), JobError> {
        super::manager::cancel_job(&self.ctx, self.job_id).await
    }

    /// Jobs that must run after this one (systemd `GetAfter`).
    #[zbus(out_args("jobs"))]
    async fn get_after(&self) -> Result<Vec<JobInfoTuple>, JobError> {
        super::manager::waiting_jobs(&self.ctx, self.job_id, true).await
    }

    /// Jobs that must run before this one (systemd `GetBefore`).
    #[zbus(out_args("jobs"))]
    async fn get_before(&self) -> Result<Vec<JobInfoTuple>, JobError> {
        super::manager::waiting_jobs(&self.ctx, self.job_id, false).await
    }
}
