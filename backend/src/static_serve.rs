// SPDX-FileCopyrightText: Hadi Cherkaoui <contact@hide.cherkaoui.ch>
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Static frontend serving (feature-gated).
//!
//! This module is compiled in two flavours, picked at build time via Cargo
//! features:
//!
//! * `serve-dir` — serves `../frontend/out` from disk through
//!   `tower_http::services::ServeDir`. Useful in development: rebuild the
//!   frontend with `pnpm build` and the next request picks up the change
//!   without recompiling Rust.
//! * `embed` — bakes `../frontend/out` into the binary at compile time via
//!   `rust_embed::Embed`. The release container uses this so it ships as a
//!   single file with no on-disk dependency.
//!
//! Enabling **both** features simultaneously is a hard compile error
//! (`compile_error!`); enabling neither is allowed and means the static
//! routes are absent — used by `cargo test`.
//!
//! In every flavour, a GET for a page URL gets that page's exported HTML
//! (`/servers?name=smp` gets `servers.html`), and any GET that matches no
//! file falls back to `index.html`.

#[cfg(all(feature = "serve-dir", feature = "embed"))]
compile_error!("features `serve-dir` and `embed` are mutually exclusive — pick exactly one");

/// True when `path` should be handled as an unknown API route rather than
/// the SPA's `index.html` fallback. Matches `/api` exactly and any path
/// starting with `/api/` so a stray `/api/typo` doesn't 200 with the SPA.
#[cfg(any(feature = "serve-dir", feature = "embed"))]
fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

/// Builds a JSON 404 for an unknown `/api/*` path. Body shape matches what
/// the frontend's fetch wrapper expects from the regular error pipeline.
#[cfg(any(feature = "serve-dir", feature = "embed"))]
fn api_not_found(path: &str) -> axum::response::Response {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse as _;
    let body = serde_json::json!({ "error": "path not found", "code": "not_found", "path": path });
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Picks the export file that answers `path`, falling back to `index.html`.
///
/// `path` has no leading slash. `exists` reports whether the export holds a
/// file under a given relative path; it is only called for paths made of
/// plain components, so `..`, drive letters and UNC prefixes never reach the
/// filesystem. With `trailingSlash: false`, Next.js exports the page
/// `/servers` as `servers.html`, so reloading a page URL only lands on its
/// own page through the `.html` candidate.
#[cfg(any(feature = "serve-dir", feature = "embed", test))]
fn export_file(path: &str, exists: impl Fn(&str) -> bool) -> String {
    use std::path::{Component, Path};

    let inside_export = Path::new(path)
        .components()
        .all(|c| matches!(c, Component::Normal(_)));
    if path.is_empty() || !inside_export {
        return "index.html".to_owned();
    }
    if exists(path) {
        return path.to_owned();
    }
    let page = format!("{path}.html");
    if exists(&page) {
        return page;
    }
    "index.html".to_owned()
}

#[cfg(test)]
mod tests {
    use super::export_file;

    /// The page and asset files `pnpm build` writes, as the backend sees them.
    const EXPORT: [&str; 5] = [
        "index.html",
        "servers.html",
        "servers/new.html",
        "servers/__next._tree.txt",
        "_next/static/chunks/app.js",
    ];

    fn resolve(path: &str) -> String {
        export_file(path, |p| EXPORT.contains(&p))
    }

    #[test]
    fn page_urls_resolve_to_their_own_html() {
        assert_eq!(resolve("servers"), "servers.html");
        assert_eq!(resolve("servers/new"), "servers/new.html");
    }

    #[test]
    fn existing_files_are_served_as_is() {
        assert_eq!(
            resolve("servers/__next._tree.txt"),
            "servers/__next._tree.txt"
        );
        assert_eq!(
            resolve("_next/static/chunks/app.js"),
            "_next/static/chunks/app.js"
        );
    }

    #[test]
    fn root_and_unknown_paths_get_the_spa_shell() {
        assert_eq!(resolve(""), "index.html");
        assert_eq!(resolve("no/such/page"), "index.html");
    }

    #[test]
    fn paths_outside_the_export_are_never_probed() {
        let probed = std::cell::RefCell::new(Vec::new());
        let file = export_file("servers/../../Cargo.toml", |p| {
            probed.borrow_mut().push(p.to_owned());
            true
        });
        assert_eq!(file, "index.html");
        assert!(probed.borrow().is_empty(), "probed {:?}", probed.borrow());
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_and_unc_paths_are_never_probed() {
        for path in ["C:/Windows/win.ini", r"\\host\share\x"] {
            assert_eq!(export_file(path, |_| true), "index.html", "{path}");
        }
    }
}

#[cfg(feature = "serve-dir")]
mod serve_dir_impl {
    use std::path::Path;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, Uri};
    use axum::response::{IntoResponse, Response};
    use tower::util::ServiceExt as _;
    use tower_http::services::{ServeDir, ServeFile};

    const FRONTEND_OUT: &str = "../frontend/out";

    /// Returns a router whose only job is to serve the static frontend
    /// bundle: each GET gets the file `export_file` picks.
    ///
    /// `ServeDir::fallback` (rather than `not_found_service`) keeps `200 OK`
    /// if `ServeDir` still rejects the picked path: the SPA can't render a
    /// deep link that arrives as a `404` (browser dev tools and some kube
    /// probes treat it as a real failure). Unknown `/api/*` paths
    /// short-circuit to a JSON 404 instead of being shadowed by `index.html`.
    pub fn router() -> Router {
        Router::new().fallback(api_or_static)
    }

    async fn api_or_static(mut req: Request<Body>) -> Response {
        if super::is_api_path(req.uri().path()) {
            return super::api_not_found(req.uri().path());
        }
        let root = Path::new(FRONTEND_OUT);
        let file = super::export_file(req.uri().path().trim_start_matches('/'), |p| {
            root.join(p).is_file()
        });
        if let Ok(uri) = format!("/{file}").parse::<Uri>() {
            *req.uri_mut() = uri;
        }
        let index = format!("{FRONTEND_OUT}/index.html");
        let svc = ServeDir::new(FRONTEND_OUT).fallback(ServeFile::new(index));
        match svc.oneshot(req).await {
            Ok(r) => r.into_response(),
            Err(e) => match e {},
        }
    }
}

#[cfg(feature = "embed")]
mod embed_impl {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{HeaderValue, StatusCode, Uri, header};
    use axum::response::{IntoResponse, Response};
    use rust_embed::Embed;

    /// Embedded copy of the Next.js static export. The path is evaluated
    /// relative to `CARGO_MANIFEST_DIR` at compile time, so the directory
    /// **must exist** when this feature is active — `pnpm build` populates
    /// it before any `cargo build --features embed` invocation. The CI
    /// pipeline and Dockerfile encode that ordering; locally the dev
    /// workflow is the same (`pnpm build` then `cargo run/build`).
    #[derive(Embed)]
    #[folder = "../frontend/out"]
    struct Assets;

    /// Returns a router whose fallback resolves any non-API GET to the
    /// matching embedded asset, a page's HTML, or `index.html` (SPA
    /// fallback). Unknown `/api/*` paths short-circuit to a JSON 404.
    pub fn router() -> Router {
        Router::new().fallback(serve_embedded)
    }

    /// Maps the request URI to an embedded asset, a page's HTML, or `index.html`.
    async fn serve_embedded(uri: Uri) -> Response {
        let raw_path = uri.path();
        if super::is_api_path(raw_path) {
            return super::api_not_found(raw_path);
        }
        // rust-embed keys are export-relative, without a leading slash.
        let file = super::export_file(raw_path.trim_start_matches('/'), |p| {
            Assets::get(p).is_some()
        });
        file_response(&file)
    }

    /// Builds a 200 response with the embedded asset's bytes and a guessed
    /// content type. Falls back to `404` if the asset is missing — should
    /// only happen if `index.html` itself wasn't bundled, which is a build
    /// error worth surfacing as 404 rather than a panic.
    fn file_response(path: &str) -> Response {
        let Some(file) = Assets::get(path) else {
            return (StatusCode::NOT_FOUND, "asset missing").into_response();
        };

        let mime = mime_guess::from_path(path).first_or_octet_stream();
        let mut response = Response::new(Body::from(file.data));
        if let Ok(value) = HeaderValue::from_str(mime.as_ref()) {
            response.headers_mut().insert(header::CONTENT_TYPE, value);
        }
        response
    }
}

// Re-exports are guarded by `not(other)` so that when someone misuses the
// crate with both features on, the only diagnostic they see is the
// `compile_error!` above — not a noisy E0428/E0252 about duplicate items.
#[cfg(all(feature = "serve-dir", not(feature = "embed")))]
pub use serve_dir_impl::router as static_router;

#[cfg(all(feature = "embed", not(feature = "serve-dir")))]
pub use embed_impl::router as static_router;
