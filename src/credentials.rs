//! Authentication for first-party HTTP destinations. Never use these helpers
//! to build a request to a model engine.
use crate::schema::{resolve_master_key, Site};
use reqwest::RequestBuilder;
use std::path::Path;

pub(crate) fn router_key(site: &Site) -> Option<&str> {
    site.routing_map()?.get("api_key")?.as_str().filter(|s| !s.is_empty())
}

pub(crate) fn router(request: RequestBuilder, site: &Site) -> RequestBuilder {
    match router_key(site) {
        Some(key) => {
            let Ok(mut value) = reqwest::header::HeaderValue::from_str(key) else {
                // Preserve reqwest's invalid-header error without downgrading to anonymous access.
                return request.header("x-api-key", key);
            };
            value.set_sensitive(true);
            request.header("x-api-key", value)
        }
        None => request,
    }
}

pub(crate) fn router_at(request: RequestBuilder, path: Option<&Path>) -> RequestBuilder {
    match path.and_then(|path| crate::schema::load_site(path).ok()) {
        Some(site) => router(request, &site),
        None => request,
    }
}

pub(crate) fn controller(request: RequestBuilder, path: Option<&Path>) -> RequestBuilder {
    match resolve_master_key(path) {
        Ok(key) => request.bearer_auth(key.key),
        Err(_) => request,
    }
}

/// The public gateway goes through the router before gateway authorization.
pub(crate) fn gateway(request: RequestBuilder, site: &Site) -> RequestBuilder {
    controller(router(request, site), Some(&site.path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_credentials_are_separate_and_router_secret_is_redacted() {
        let home = crate::daemon::master_key_tests::setup_env();
        crate::daemon::master_key_tests::write_key_file(home.dir.path(), "control-private");
        let path = home.dir.path().join("cluster.yaml");
        std::fs::write(&path, "routing:\n  api_key: router-private\n").unwrap();
        let site = crate::schema::load_site(&path).unwrap();
        let client = reqwest::Client::new();
        let request = || client.get("http://127.0.0.1:1/");
        let read = router(request(), &site).build().unwrap();
        assert_eq!(read.headers()["x-api-key"], "router-private");
        assert!(!read.headers().contains_key("authorization"));
        assert!(!format!("{read:?}").contains("router-private"));
        let mutation = controller(request(), Some(&path)).build().unwrap();
        assert!(!mutation.headers().contains_key("x-api-key"));
        assert_eq!(mutation.headers()["authorization"], "Bearer control-private");
        std::fs::write(&path, "routing: {}\n").unwrap();
        let default = router_at(request(), Some(&path)).build().unwrap();
        assert!(default.headers().is_empty());
    }
}
