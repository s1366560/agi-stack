use super::*;
use agistack_core::agent::session::ContentBlock;

/// Only race the remote computation. CompactionStart/End and the durable
/// surface replacement must always be allowed to finish their transactions.
pub(super) struct TurnSummarizer {
    pub(super) inner: PrefixReusingLlmSummarizer,
    pub(super) cancel: LoopCancellation,
}

const SUMMARY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[async_trait::async_trait]
impl CompactionSummarizerPort for TurnSummarizer {
    async fn summarize(
        &self,
        messages: &[agistack_core::DerivedModelMessage],
    ) -> CoreResult<String> {
        let raced = self
            .cancel
            .until_cancelled(tokio::time::timeout(
                SUMMARY_TIMEOUT,
                self.inner.summarize(messages),
            ))
            .await
            .ok_or_else(|| CoreError::Cancelled("summary cancelled".into()))?;
        match raced {
            Ok(res) => res,
            Err(_) => {
                tracing::warn!(
                    timeout_secs = SUMMARY_TIMEOUT.as_secs(),
                    "Stage-2 LLM compaction summarizer timed out; falling back to extractive summary"
                );
                agistack_core::ExtractiveCompactionSummarizer
                    .summarize(messages)
                    .await
            }
        }
    }
}

impl HarnessRuntime {
    pub(super) fn build_user_content_blocks(
        &self,
        tenant_id: &str,
        session_id: &str,
        prompt: &str,
        attachment_ids: &[String],
    ) -> CoreResult<Vec<ContentBlock>> {
        let mut user_blocks = Vec::new();
        if !prompt.is_empty() || attachment_ids.is_empty() {
            user_blocks.push(ContentBlock::Text {
                text: prompt.to_string(),
            });
        }
        if let Some(store) = &self.attachments {
            for att_id in attachment_ids {
                if let Some((meta, bytes)) = store.read_bytes_for_tenant(tenant_id, att_id)? {
                    if meta.session_id != session_id {
                        continue;
                    }
                    if meta.mime_type.starts_with("image/") {
                        user_blocks.push(ContentBlock::ImageRef {
                            media_id: meta.id,
                            mime_type: meta.mime_type,
                            offloaded: false,
                        });
                    } else if let Ok(text) = std::str::from_utf8(&bytes) {
                        let preview: String = text.chars().take(16_384).collect();
                        user_blocks.push(ContentBlock::Text {
                            text: format!(
                                "[Attachment {} ({}, {} bytes)]\n{}",
                                meta.filename, meta.mime_type, meta.byte_size, preview
                            ),
                        });
                    } else {
                        user_blocks.push(ContentBlock::Text {
                            text: format!(
                                "[Binary Attachment {} ({}, {} bytes, id={})]",
                                meta.filename, meta.mime_type, meta.byte_size, meta.id
                            ),
                        });
                    }
                }
            }
        }
        Ok(user_blocks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachments::{AttachmentMeta, AttachmentStorePort, LocalImageOffloadAuthority};
    use agistack_adapters_mem::InMemorySessionPersistence;
    use agistack_core::agent::image_offload::ImageOffloadAuthority;
    use agistack_core::{DerivedModelMessage, ModelStepOutput, SurfaceModelPort};
    use std::collections::BTreeMap;
    use std::sync::RwLock;

    struct CancelDuringSummary(LoopCancellation);

    #[async_trait::async_trait]
    impl SurfaceModelPort for CancelDuringSummary {
        async fn generate_step(
            &self,
            _: &EpochHeader,
            _: &[DerivedModelMessage],
        ) -> CoreResult<ModelStepOutput> {
            self.0.cancel();
            std::future::pending().await
        }
    }

    type StoredAttachmentRow = (String, AttachmentMeta, Vec<u8>);

    #[derive(Default)]
    struct ScopedMemAttachmentStore {
        rows: RwLock<BTreeMap<String, StoredAttachmentRow>>,
    }

    impl AttachmentStorePort for ScopedMemAttachmentStore {
        fn save_bytes(
            &self,
            session_id: &str,
            filename: &str,
            mime_type: &str,
            bytes: &[u8],
        ) -> CoreResult<AttachmentMeta> {
            self.save_bytes_for_tenant("default", session_id, filename, mime_type, bytes)
        }

        fn save_bytes_for_tenant(
            &self,
            tenant_id: &str,
            session_id: &str,
            filename: &str,
            mime_type: &str,
            bytes: &[u8],
        ) -> CoreResult<AttachmentMeta> {
            let id = format!("att-{}-{}", tenant_id, self.rows.read().unwrap().len() + 1);
            let meta = AttachmentMeta {
                id: id.clone(),
                session_id: session_id.to_string(),
                filename: filename.to_string(),
                mime_type: mime_type.to_string(),
                byte_size: bytes.len() as u64,
                sha256: "abc".into(),
                created_at_ms: 1,
            };
            self.rows
                .write()
                .unwrap()
                .insert(id, (tenant_id.to_string(), meta.clone(), bytes.to_vec()));
            Ok(meta)
        }

        fn get_meta(&self, id: &str) -> CoreResult<Option<AttachmentMeta>> {
            Ok(self.rows.read().unwrap().get(id).map(|(_, m, _)| m.clone()))
        }

        fn get_meta_for_tenant(
            &self,
            tenant_id: &str,
            id: &str,
        ) -> CoreResult<Option<AttachmentMeta>> {
            Ok(self
                .rows
                .read()
                .unwrap()
                .get(id)
                .filter(|(t, _, _)| t == tenant_id)
                .map(|(_, m, _)| m.clone()))
        }

        fn read_bytes(&self, id: &str) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
            Ok(self
                .rows
                .read()
                .unwrap()
                .get(id)
                .map(|(_, m, b)| (m.clone(), b.clone())))
        }

        fn read_bytes_for_tenant(
            &self,
            tenant_id: &str,
            id: &str,
        ) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
            Ok(self
                .rows
                .read()
                .unwrap()
                .get(id)
                .filter(|(t, _, _)| t == tenant_id)
                .map(|(_, m, b)| (m.clone(), b.clone())))
        }

        fn list_for_session(&self, session_id: &str) -> CoreResult<Vec<AttachmentMeta>> {
            Ok(self
                .rows
                .read()
                .unwrap()
                .values()
                .filter(|(_, m, _)| m.session_id == session_id)
                .map(|(_, m, _)| m.clone())
                .collect())
        }

        fn list_for_session_for_tenant(
            &self,
            tenant_id: &str,
            session_id: &str,
        ) -> CoreResult<Vec<AttachmentMeta>> {
            Ok(self
                .rows
                .read()
                .unwrap()
                .values()
                .filter(|(t, m, _)| t == tenant_id && m.session_id == session_id)
                .map(|(_, m, _)| m.clone())
                .collect())
        }

        fn exists_for_session(&self, session_id: &str, media_id: &str) -> CoreResult<bool> {
            Ok(self
                .rows
                .read()
                .unwrap()
                .get(media_id)
                .is_some_and(|(_, m, _)| m.session_id == session_id))
        }

        fn exists_for_session_for_tenant(
            &self,
            tenant_id: &str,
            session_id: &str,
            media_id: &str,
        ) -> CoreResult<bool> {
            Ok(self
                .rows
                .read()
                .unwrap()
                .get(media_id)
                .is_some_and(|(t, m, _)| t == tenant_id && m.session_id == session_id))
        }
    }

    #[tokio::test]
    async fn cancel_interrupts_an_unresponsive_summary_model() {
        let cancel = LoopCancellation::new();
        let summarizer = TurnSummarizer {
            cancel: cancel.clone(),
            inner: PrefixReusingLlmSummarizer {
                model: Arc::new(CancelDuringSummary(cancel)),
                header: EpochHeader {
                    provider: "local".into(),
                    model: "test".into(),
                    reasoning_effort: None,
                    max_tokens: None,
                    tool_names: vec![],
                },
                tools: vec![],
            },
        };
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(1), summarizer.summarize(&[]))
                .await
                .expect("cancellation must interrupt summarization");
        assert!(matches!(result, Err(CoreError::Cancelled(_))));
    }

    #[tokio::test]
    async fn user_content_blocks_and_image_offload_authority_enforce_tenant_scope() {
        let store = Arc::new(ScopedMemAttachmentStore::default());
        let att_text = store
            .save_bytes_for_tenant("tenant-a", "s1", "secret.txt", "text/plain", b"SECRET_A")
            .unwrap();
        let att_img = store
            .save_bytes_for_tenant("tenant-a", "s1", "shot.png", "image/png", b"\x89PNG")
            .unwrap();

        let rt = HarnessRuntime::new(
            crate::HarnessConfig::default(),
            Arc::new(InMemorySessionPersistence::new()),
            Arc::new(CancelDuringSummary(LoopCancellation::new())),
        )
        .with_attachments(Arc::clone(&store) as Arc<dyn AttachmentStorePort>);

        // Tenant A sees its own text & image blocks on session `s1`.
        let blocks_a = rt
            .build_user_content_blocks(
                "tenant-a",
                "s1",
                "hello",
                &[att_text.id.clone(), att_img.id.clone()],
            )
            .unwrap();
        assert_eq!(blocks_a.len(), 3);

        // Tenant B on reused session `s1` MUST NOT see Tenant A's text or image blocks.
        let blocks_b = rt
            .build_user_content_blocks(
                "tenant-b",
                "s1",
                "hello",
                &[att_text.id.clone(), att_img.id.clone()],
            )
            .unwrap();
        assert_eq!(blocks_b.len(), 1);
        let serialized_b = format!("{blocks_b:?}");
        assert!(!serialized_b.contains("SECRET_A"));
        assert!(!serialized_b.contains(&att_img.id));

        // LocalImageOffloadAuthority::for_tenant allows Tenant A and denies Tenant B.
        let auth_a = LocalImageOffloadAuthority::for_tenant(Arc::clone(&store) as _, "tenant-a");
        let auth_b = LocalImageOffloadAuthority::for_tenant(Arc::clone(&store) as _, "tenant-b");
        assert!(auth_a.permits("s1", "gen", &att_img.id).await.unwrap());
        assert!(!auth_b.permits("s1", "gen", &att_img.id).await.unwrap());
    }
}
