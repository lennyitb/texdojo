//! The small public homepage at the base path, and its diagram.

use axum::extract::State;
use axum::http::header;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::Router;

use crate::SharedState;

const PAGE: &str = include_str!("home.html");
const DIAGRAM: &str = include_str!("../../../docs/img/yinyang.svg");
/// The editor's app icon ("Torii and sun"), cropped to its tile.
const ICON: &str = include_str!("../assets/icon.svg");
/// The editor's welcome title font (SIL Open Font License, assets/Rosarivo-OFL.txt).
const TITLE_FONT: &[u8] = include_bytes!("../assets/Rosarivo-Regular.ttf");

/// Routes for the homepage: `{base}`, `{base}/`, and its diagram, icon and title font
/// (or `/` with no base).
pub fn routes(base: &str) -> Router<SharedState> {
    let r = Router::new()
        .route(&format!("{base}/"), get(page))
        .route(&format!("{base}/yinyang.svg"), get(diagram))
        .route(&format!("{base}/icon.svg"), get(icon))
        .route(&format!("{base}/Rosarivo-Regular.ttf"), get(title_font));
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

async fn icon() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        ICON,
    )
}

async fn title_font() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "font/ttf"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        TITLE_FONT,
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn page_links_use_the_base_path() {
        let html = super::render("/texdojo");
        assert!(html.contains("src=\"/texdojo/yinyang.svg\""));
        assert!(html.contains("src=\"/texdojo/icon.svg\""));
        assert!(html.contains("url(\"/texdojo/Rosarivo-Regular.ttf\")"));
        assert!(!html.contains("{{"));
    }
}
