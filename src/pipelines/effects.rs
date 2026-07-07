use std::future::Future;
use std::pin::Pin;

use crate::domain::{PipelineDiagnosticKind, PipelineEffects, StoreCommand};
use crate::store::{SqliteStore, StoreError};

pub trait StoreCommandApplier: Send + Sync {
    fn apply_store_command<'a>(
        &'a self,
        command: &'a StoreCommand,
    ) -> Pin<Box<dyn Future<Output = Result<(), StoreError>> + Send + 'a>>;
}

/// Runs the post-pipeline effects (Telegram notifications + diagnostics) for a finished
/// pipeline job. Implemented by `PostPipelineEffectsHandler` and injected into each
/// pipeline so the effects run **inside the lane job**, on the session's serial worker,
/// right after the store commands are applied. Keeping execution in the job is what
/// restores per-session side-effect ordering (see docs/actor-runtime.md §4.3 / §9).
///
/// Object-safe on purpose: pipelines hold it as `Arc<dyn PipelineEffectsExecutor>` and so
/// never have to thread the concrete notify/diagnostic sink types through their generics.
pub trait PipelineEffectsExecutor: Send + Sync {
    fn execute<'a>(
        &'a self,
        effects: &'a PipelineEffects,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

impl StoreCommandApplier for SqliteStore {
    fn apply_store_command<'a>(
        &'a self,
        command: &'a StoreCommand,
    ) -> Pin<Box<dyn Future<Output = Result<(), StoreError>> + Send + 'a>> {
        Box::pin(async move { SqliteStore::apply_store_command(self, command).await })
    }
}

pub async fn apply_store_commands<A>(store_commands: &A, effects: &mut PipelineEffects)
where
    A: StoreCommandApplier,
{
    let commands = std::mem::take(&mut effects.store_commands);
    for command in &commands {
        if let Err(error) = store_commands.apply_store_command(command).await {
            effects.record_diagnostic(
                PipelineDiagnosticKind::MappingStoreFailed,
                format!("failed to apply store command: {error}"),
            );
        }
    }
    effects.store_commands = commands;
}
