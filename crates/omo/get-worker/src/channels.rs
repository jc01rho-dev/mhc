//! Port of `src/channels.ts`: the channel pointer comes from the mirrored R2 pointer only.

use crate::bindings::{CacheKey, CachePopulation, FetchError};
use crate::datapoint::{
    DownloadEvent, RequestKind, ServedFrom, is_qa_install, record_download, request_country,
};
use crate::env::RequestContext;
use crate::http::{Body, Method, Request, Response};
use crate::release_names::{Channel, channel_pointer_key, is_release_version};

pub const POINTER_TTL_SECONDS: u64 = 60;

// The R2 pointer moves only after a verified mirror. Without it the channel answers 503: any other
// source could name an older release, and an installer would take it.
fn version_of(ctx: &RequestContext<'_>, channel: Channel) -> Option<String> {
    let object = ctx
        .env
        .releases
        .get(&channel_pointer_key(channel))
        .ok()
        .flatten()?;
    let version = object.text().trim().to_string();
    is_release_version(&version).then_some(version)
}

/// `serveChannel`: an edge-cache hit short-circuits; a miss resolves the pointer and
/// queues the cache population; a GET of an ok response is counted.
pub fn serve_channel(
    request: &Request,
    ctx: &RequestContext<'_>,
    channel: Channel,
) -> Result<Response, FetchError> {
    let cache_key = CacheKey::get(format!("https://get.omo.dev/channels/{channel}"));
    let response = match ctx.cache.match_request(&cache_key) {
        Some(cached) => cached,
        None => {
            let Some(version) = version_of(ctx, channel) else {
                return Ok(Response::new(
                    503,
                    Some(Body::Text("channel unavailable\n".to_string())),
                )
                .with_header("Cache-Control", "no-store"));
            };
            let fresh = Response::new(200, Some(Body::Text(format!("{version}\n"))))
                .with_header("Content-Type", "text/plain; charset=utf-8")
                .with_header(
                    "Cache-Control",
                    format!("public, max-age={POINTER_TTL_SECONDS}"),
                )
                .with_header("X-Omo-Source", "r2");
            ctx.wait_until.wait_until(CachePopulation {
                key: cache_key,
                response: fresh.clone(),
            });
            fresh
        }
    };
    if request.method == Method::Get && response.ok() {
        record_download(
            ctx.env.downloads.as_ref(),
            &DownloadEvent {
                kind: RequestKind::Channel,
                source: ServedFrom::Worker,
                version: response.body_text().trim().to_string(),
                asset: channel.to_string(),
                country: request_country(request),
                qa: is_qa_install(request),
            },
        );
    }
    Ok(response)
}
