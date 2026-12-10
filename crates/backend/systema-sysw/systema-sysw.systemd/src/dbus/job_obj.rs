//! Per-job D-Bus object (bridge).
//!
//! Mirrors systemd's `org.freedesktop.systemd1.Job` interface.  The mirror
//! only keeps running jobs; completed jobs are removed and their object is
//! unregistered by the event loop.

use std::sync::Arc;

use zbus::interface;
use zbus::OwnedObjectPath;

use super::manager::{unit_object_path, JobInfoTuple};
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
    async fn cancel(&self) -> zbus::fdo::Result<()> {
        let request = sysa::proto::CancelJobRequest {
            job_id: self.job_id,
        };
        let reply: sysa::proto::CancelJobResult = self
            .ctx
            .client
            .call("manager.cancel_job", &request)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if reply.success {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(reply.message))
        }
    }

    /// Jobs that must run after this one (systemd `GetAfter`).
    async fn get_after(&self) -> Vec<JobInfoTuple> {
        Vec::new()
    }

    /// Jobs that must run before this one (systemd `GetBefore`).
    async fn get_before(&self) -> Vec<JobInfoTuple> {
        Vec::new()
    }
}
