//! Static file serving for the guest SPA.
//!
//! Files are served from the configured directory with an `index.html`
//! fallback so client-side routes such as `/g/<token>` load the SPA. A missing
//! directory is logged at startup and simply serves 404s for unmatched routes.

use std::path::Path;

use axum::Json;
use axum::Router;
use axum::http::HeaderValue;
use axum::http::header::CACHE_CONTROL;
use axum::response::IntoResponse;
use axum::routing::any;
use serde_json::json;
use tower::ServiceBuilder;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;

const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// Attaches static file serving with SPA fallback to `router`.
///
/// Hashed assets under `/assets/` are served with immutable cache headers,
/// while `index.html` responses use `no-cache` so browsers revalidate on
/// every deploy. Unknown `/api/` paths return a JSON 404 instead of the SPA.
/// When `static_dir` does not exist a warning is logged and unmatched routes
/// keep the default 404 response, so the service can start before the
/// frontend has been built.
pub fn attach_static(router: Router, static_dir: &Path) -> Router {
    let router = router
        .route("/api", any(api_not_found))
        .route("/api/{*rest}", any(api_not_found));
    if !static_dir.is_dir() {
        tracing::warn!(
            static_dir = %static_dir.display(),
            "static directory does not exist; unmatched routes will return 404"
        );
        return router;
    }
    let index = static_dir.join("index.html");
    let assets = ServiceBuilder::new()
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static(IMMUTABLE_CACHE_CONTROL),
        ))
        .service(ServeDir::new(static_dir.join("assets")));
    let index_files = ServiceBuilder::new()
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        ))
        .service(ServeDir::new(static_dir).fallback(ServeFile::new(index)));
    router
        .nest_service("/assets", assets)
        .fallback_service(index_files)
}

async fn api_not_found() -> impl IntoResponse {
    (
        axum::http::StatusCode::NOT_FOUND,
        Json(json!({"error": "not found"})),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use axum::Router;
    use axum::body::Body;
    use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
    use axum::http::{HeaderMap, Request, StatusCode};
    use http_body_util::BodyExt;
    use tempfile::tempdir;
    use tower::ServiceExt;

    use super::*;

    async fn body_text(response: axum::response::Response) -> String {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body should collect")
            .to_bytes();
        String::from_utf8(bytes.to_vec()).expect("body should be utf8")
    }

    #[tokio::test]
    async fn should_serve_index_fallback_for_unknown_paths() {
        // Arrange
        let dir = tempdir().expect("temp dir should be created");
        fs::write(dir.path().join("index.html"), "<html>guestcall-spa</html>")
            .expect("index should be written");
        let router: Router = attach_static(Router::new(), dir.path());
        let request = Request::builder()
            .method("GET")
            .uri("/g/sometoken")
            .body(Body::empty())
            .expect("request should build");

        // Act
        let response = router
            .oneshot(request)
            .await
            .expect("router should respond");

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_text(response).await, "<html>guestcall-spa</html>");
    }

    #[tokio::test]
    async fn should_serve_existing_asset_file() {
        // Arrange
        let dir = tempdir().expect("temp dir should be created");
        fs::create_dir_all(dir.path().join("assets")).expect("assets dir should be created");
        fs::write(dir.path().join("assets/app.js"), "console.log('hi')")
            .expect("asset should be written");
        let router: Router = attach_static(Router::new(), dir.path());
        let request = Request::builder()
            .method("GET")
            .uri("/assets/app.js")
            .body(Body::empty())
            .expect("request should build");

        // Act
        let response = router
            .oneshot(request)
            .await
            .expect("router should respond");

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_text(response).await, "console.log('hi')");
    }

    async fn get(router: &Router, uri: &str) -> (StatusCode, HeaderMap, String) {
        let request = Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("request should build");
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("router should respond");
        let status = response.status();
        let headers = response.headers().clone();
        (status, headers, body_text(response).await)
    }

    fn cache_control(headers: &HeaderMap) -> Option<&str> {
        headers
            .get(CACHE_CONTROL)
            .map(|value| value.to_str().expect("cache-control should be ascii"))
    }

    #[tokio::test]
    async fn should_set_no_cache_on_index_html() {
        // Arrange
        let dir = tempdir().expect("temp dir should be created");
        fs::write(dir.path().join("index.html"), "<html>guestcall-spa</html>")
            .expect("index should be written");
        let router = attach_static(Router::new(), dir.path());

        // Act & Assert
        for uri in ["/", "/g/sometoken"] {
            let (status, headers, body) = get(&router, uri).await;
            assert_eq!(status, StatusCode::OK, "uri {uri}");
            assert_eq!(cache_control(&headers), Some("no-cache"), "uri {uri}");
            assert_eq!(body, "<html>guestcall-spa</html>", "uri {uri}");
        }
    }

    #[tokio::test]
    async fn should_set_immutable_on_assets() {
        // Arrange
        let dir = tempdir().expect("temp dir should be created");
        fs::create_dir_all(dir.path().join("assets")).expect("assets dir should be created");
        fs::write(dir.path().join("assets/app.js"), "console.log('hi')")
            .expect("asset should be written");
        fs::write(dir.path().join("favicon.ico"), "icon").expect("root file should be written");
        let router = attach_static(Router::new(), dir.path());

        // Act
        let (asset_status, asset_headers, asset_body) = get(&router, "/assets/app.js").await;
        let (root_status, root_headers, root_body) = get(&router, "/favicon.ico").await;

        // Assert
        assert_eq!(asset_status, StatusCode::OK);
        assert_eq!(
            cache_control(&asset_headers),
            Some("public, max-age=31536000, immutable")
        );
        assert_eq!(asset_body, "console.log('hi')");
        assert_eq!(root_status, StatusCode::OK);
        assert_ne!(
            cache_control(&root_headers),
            Some("public, max-age=31536000, immutable")
        );
        assert_eq!(root_body, "icon");
    }

    #[tokio::test]
    async fn should_return_404_for_unknown_api_paths() {
        // Arrange
        let dir = tempdir().expect("temp dir should be created");
        fs::write(dir.path().join("index.html"), "<html>guestcall-spa</html>")
            .expect("index should be written");
        let router = attach_static(Router::new(), dir.path());

        // Act
        let (status, headers, body) = get(&router, "/api/nope").await;

        // Assert
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(body, r#"{"error":"not found"}"#);
    }

    #[tokio::test]
    async fn should_return_404_when_static_dir_is_missing() {
        // Arrange
        let missing = Path::new("/path/that/does/not/exist/guestcall-static");
        let router: Router = attach_static(Router::new(), missing);
        let request = Request::builder()
            .method("GET")
            .uri("/g/sometoken")
            .body(Body::empty())
            .expect("request should build");

        // Act
        let response = router
            .oneshot(request)
            .await
            .expect("router should respond");

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
