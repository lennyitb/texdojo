//! The small public homepage at the base path, and its diagram.

use axum::extract::State;
use axum::http::header;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::Router;

use crate::SharedState;

const PAGE: &str = include_str!("home.html");
const DIAGRAM: &str = include_str!("../../../docs/img/yinyang.svg");

/// Routes for the homepage: `{base}`, `{base}/` and `{base}/yinyang.svg` (or `/` with no base).
pub fn routes(base: &str) -> Router<SharedState> {
    let r = Router::new()
        .route(&format!("{base}/"), get(page))
        .route(&format!("{base}/yinyang.svg"), get(diagram));
    if base.is_empty() {
        r
    } else {
        r.route(base, get(page))
    }
}

async fn page(State(state): State<SharedState>) -> Html<String> {
    Html(render(&state.cfg.base_path))
}

fn render(base: &str) -> String {
    PAGE.replace("{{base}}", base)
}

async fn diagram() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        DIAGRAM,
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn page_links_use_the_base_path() {
        let html = super::render("/texdojo");
        assert!(html.contains("src=\"/texdojo/yinyang.svg\""));
        assert!(!html.contains("{{"));
    }
}
