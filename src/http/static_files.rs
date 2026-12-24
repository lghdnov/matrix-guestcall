//! Static file serving for the guest SPA.
//!
//! Files are served from the configured directory with an `index.html`
//! fallback so client-side routes such as `/g/<token>` load the SPA. A missing
//! directory is logged at startup and simply serves 404s for unmatched routes.

use std::path::Path;

use axum::Router;
use tower_http::services::{ServeDir, ServeFile};

/// Attaches static file serving with SPA fallback to `router`.
///
/// When `static_dir` does not exist a warning is logged and unmatched routes
/// keep the default 404 response, so the service can start before the
/// frontend has been built.
pub fn attach_static(router: Router, static_dir: &Path) -> Router {
    if !static_dir.is_dir() {
        tracing::warn!(
            static_dir = %static_dir.display(),
            "static directory does not exist; unmatched routes will return 404"
        );
        return router;
    }
    let index = static_dir.join("index.html");
    let files = ServeDir::new(static_dir).fallback(ServeFile::new(index));
    router.fallback_service(files)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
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
