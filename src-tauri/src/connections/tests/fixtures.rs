//! Shared fixtures for the engine and the desktop integration tests.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::model::{ConnectionDraft, SecretInput};
use super::Service;

impl Service {
    pub fn new_for_test(path: PathBuf) -> Self {
        Self::new(path, Arc::new(super::secrets::MemoryStore::default()))
    }

    pub async fn open_sqlite_for_test(&self, id: &str, name: &str, path: &Path) -> Result<(), String> {
        let mut draft = ConnectionDraft::blank(crate::connections::model::Engine::Sqlite);
        draft.id = Some(id.to_owned());
        draft.name = name.to_owned();
        draft.file_path = path.display().to_string();
        self.save(draft, SecretInput::default()).await.map_err(|err| err.message())?;
        let outcome = self.open(id, SecretInput::default()).await?;
        if !outcome.connected {
            let detail = outcome
                .report
                .stages
                .iter()
                .map(|stage| format!("{}:{:?}:{}", stage.label, stage.status, stage.message))
                .collect::<Vec<_>>()
                .join(" | ");
            return Err(format!(
                "测试连接没有打开：{} {}",
                outcome.report.summary.unwrap_or_default(),
                detail
            ));
        }
        Ok(())
    }
}
