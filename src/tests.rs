use crate::{App, auth, http_client, store::Store};
use anyhow::Result;

pub(super) fn app(store: Store) -> Result<App> {
    Ok(App {
        image_cache: crate::image_delivery::Cache::new(
            store.path.with_extension("test-image-cache"),
            4 * 1024 * 1024,
            0,
        ),
        store,
        search: crate::search::SearchIndex::default(),
        auth: auth::Auth::new(None, false)?,
        http: http_client()?,
        admin_origin: "https://admin.example.test".into(),
        public_origin: "https://example.test".into(),
        push: None,
        websub_hub: None,
        ocr: crate::ocr::Queue::new(),
    })
}
