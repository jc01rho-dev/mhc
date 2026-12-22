//! Port of senpi packages/ai/src/api/google-interactions.lazy.ts.

use std::sync::Arc;

use crate::api::google_interactions;
use crate::api::lazy::{LazyApiCapabilities, lazy_api};
use crate::types::{
    AssistantMessageEventStream, Context, Model, ProviderStreams, SimpleStreamOptions,
    StreamOptions,
};

struct GoogleInteractionsModule;

impl ProviderStreams for GoogleInteractionsModule {
    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        google_interactions::stream(model, context, options)
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        google_interactions::stream_simple(model, context, options)
    }
}

pub fn google_interactions_api() -> Arc<dyn ProviderStreams> {
    lazy_api(
        Arc::new(|| Ok(Arc::new(GoogleInteractionsModule) as Arc<dyn ProviderStreams>)),
        LazyApiCapabilities::default(),
    )
}
