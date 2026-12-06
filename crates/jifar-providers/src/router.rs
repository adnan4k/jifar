//! Picks the ASR provider by meeting language: each language goes to the
//! provider that supports it (Addis Scribe for Afaan Oromo and other
//! Ethiopian languages, Gemini for English). The transcription service sees
//! one [`AsrProvider`].

use std::sync::Arc;

use async_trait::async_trait;

use crate::{AsrProvider, AudioChunk, LangCode, ProviderError, RawSegment};

pub struct LanguageRouter {
    routes: Vec<(&'static [&'static str], Arc<dyn AsrProvider>)>,
    fallback: Arc<dyn AsrProvider>,
}

impl LanguageRouter {
    /// Languages without a route go to `fallback`, which reports
    /// unsupported ones as `Permanent` itself.
    pub fn new(fallback: Arc<dyn AsrProvider>) -> Self {
        Self {
            routes: Vec::new(),
            fallback,
        }
    }

    /// Sends `languages` to `provider`. Earlier routes win.
    pub fn route(
        mut self,
        languages: &'static [&'static str],
        provider: Arc<dyn AsrProvider>,
    ) -> Self {
        self.routes.push((languages, provider));
        self
    }

    /// The provider that transcribes `language`.
    pub fn provider_for(&self, language: &LangCode) -> &Arc<dyn AsrProvider> {
        self.routes
            .iter()
            .find(|(langs, _)| langs.contains(&language.as_str()))
            .map_or(&self.fallback, |(_, p)| p)
    }
}

#[async_trait]
impl AsrProvider for LanguageRouter {
    fn id(&self) -> &'static str {
        "language-router"
    }

    async fn transcribe(
        &self,
        chunk: &AudioChunk,
        language: &LangCode,
    ) -> Result<Vec<RawSegment>, ProviderError> {
        self.provider_for(language)
            .transcribe(chunk, language)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Named(&'static str);

    #[async_trait]
    impl AsrProvider for Named {
        fn id(&self) -> &'static str {
            self.0
        }
        async fn transcribe(
            &self,
            _: &AudioChunk,
            _: &LangCode,
        ) -> Result<Vec<RawSegment>, ProviderError> {
            Ok(vec![RawSegment {
                start_ms: 0,
                end_ms: 1,
                text: self.0.into(),
                confidence: None,
            }])
        }
    }

    #[tokio::test]
    async fn routes_by_language() {
        let router = LanguageRouter::new(Arc::new(Named("scribe")))
            .route(&["en"], Arc::new(Named("gemini")));
        let chunk = AudioChunk {
            request_id: "j".into(),
            path: "x.wav".into(),
            start_ms: 0,
            end_ms: 1,
        };
        let by = |l: &str| {
            let lang = LangCode::new(l).unwrap();
            let router = &router;
            let chunk = &chunk;
            async move {
                router.transcribe(chunk, &lang).await.unwrap()[0]
                    .text
                    .clone()
            }
        };
        assert_eq!(by("en").await, "gemini");
        assert_eq!(by("om").await, "scribe");
        assert_eq!(by("am").await, "scribe");
    }
}
