use super::HostedRequestLease;
use std::{sync::Arc, time::Duration};

use rand::RngCore;
use rmcp::{
    model::{CallToolResult, Content},
    ErrorData,
};
use tokio_util::sync::CancellationToken;

// Stays under the 60 s default request timeout of common MCP clients, so the job id arrives.
#[cfg(not(test))]
const WAIT: Duration = Duration::from_secs(45);
#[cfg(test)]
const WAIT: Duration = Duration::from_millis(100);

#[derive(Clone)]
pub(crate) struct Context {
    pub(super) lease: Arc<HostedRequestLease>,
    pub(super) cancellation: CancellationToken,
    pub(super) deadline: Option<tokio::time::Instant>,
}

fn store_error(_: crate::error::Error) -> ErrorData {
    ErrorData::internal_error("research job store unavailable; retry the call", None)
}

impl Context {
    pub(crate) async fn start(
        &self,
        profile: crate::mcp::Profile,
        provider: &'static str,
        work: impl std::future::Future<Output = Result<CallToolResult, ErrorData>> + Send + 'static,
    ) -> Result<CallToolResult, ErrorData> {
        let mut bytes = [0; 24];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        use base64::Engine;
        let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let ctx = self.clone();
        let job = id.clone();
        // Admission and spawning stay together even if the caller disconnects during SQLite I/O.
        let admission = tokio::spawn(async move {
            if !ctx
                .lease
                .store
                .create_research_job(&job, &ctx.lease.key_id, provider, profile.path())
                .await
                .map_err(store_error)?
            {
                return Err(ErrorData::invalid_params("Two research jobs are already running for this key; poll an existing session or wait for it to finish.", None));
            }
            let request_id = ctx.lease.request_id.clone();
            let charged = ctx.lease.charged.clone();
            tokio::spawn(crate::usage::HOSTED_REQUEST_ID.scope(request_id, crate::usage::HOSTED_CHARGE.scope(charged, async move {
                let outcome = tokio::select! {
                    biased;
                    _ = ctx.cancellation.cancelled() => Err(ErrorData::internal_error(if ctx.lease._subject.as_ref().is_some_and(crate::gateway::team::SubjectLease::removed) { "Research cancelled because team membership was removed." } else { "Research interrupted by server update; start a new deep_research call." }, None)),
                    _ = super::context_expired(ctx.deadline) => Err(ErrorData::internal_error("Research cancelled because request context expired.", None)),
                    result = work => result,
                };
                let (result, error) = match outcome {
                    Ok(reply) => match serde_json::to_string(&reply) {
                        Ok(json) => (Some(json), None),
                        Err(_) => (None, Some("Research result could not be stored.".to_string())),
                    },
                    Err(error) => (None, Some(error.message.to_string())),
                };
                if ctx.lease._subject.as_ref().is_some_and(crate::gateway::team::SubjectLease::removed) && ctx.cancellation.is_cancelled() {
                    let _ = sqlx::query("UPDATE research_job SET status='cancelled',error='Research cancelled because team membership was removed.',finished_at=unixepoch() WHERE id=? AND status='running'").bind(&job).execute(ctx.lease.store.pool()).await;
                } else {
                    let _ = ctx.lease.store.finish_research_job(&job, result.as_deref(), error.as_deref()).await;
                }
            })));
            Ok(())
        });
        admission
            .await
            .map_err(|_| ErrorData::internal_error("research admission interrupted", None))??;
        self.poll(&id, profile).await
    }

    pub(crate) async fn poll(
        &self,
        id: &str,
        profile: crate::mcp::Profile,
    ) -> Result<CallToolResult, ErrorData> {
        self.wait(id, profile, WAIT).await
    }

    async fn wait(
        &self,
        id: &str,
        profile: crate::mcp::Profile,
        timeout: Duration,
    ) -> Result<CallToolResult, ErrorData> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let Some((status, result, error)) = self
                .lease
                .store
                .research_job(id, &self.lease.key_id, profile.path())
                .await
                .map_err(store_error)?
            else {
                return Err(ErrorData::invalid_params(
                    "research session not found",
                    None,
                ));
            };
            if let Some(error) = error {
                return Ok(CallToolResult::error(vec![Content::text(error)]));
            }
            if let Some(result) = result {
                return serde_json::from_str(&result)
                    .map_err(|_| ErrorData::internal_error("research result unavailable", None));
            }
            if tokio::time::Instant::now() >= deadline {
                let mut reply = CallToolResult::success(vec![Content::text(format!("Research {status}. Call deep_research again with session \"research:{id}\" to poll."))]);
                let mut meta = rmcp::model::Meta::new();
                meta.0.insert(
                    "fetchira/research_session".into(),
                    format!("research:{id}").into(),
                );
                reply.meta = Some(meta);
                return Ok(reply);
            }
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(250)),
            )
            .await;
        }
    }
}
