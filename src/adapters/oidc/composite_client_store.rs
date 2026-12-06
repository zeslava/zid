// Объединение статических клиентов (конфиг-файл) и динамически зарегистрированных (БД)

use std::sync::Arc;

use crate::ports::{client_store::ClientStore, entities::OAuthClient, error::Error};

/// Поиск сначала в статическом хранилище: динамический клиент не может перекрыть клиента из конфига.
/// Регистрация всегда пишет в динамическое хранилище.
pub struct CompositeClientStore {
    static_store: Arc<dyn ClientStore>,
    dynamic_store: Arc<dyn ClientStore>,
}

impl CompositeClientStore {
    pub fn new(static_store: Arc<dyn ClientStore>, dynamic_store: Arc<dyn ClientStore>) -> Self {
        CompositeClientStore {
            static_store,
            dynamic_store,
        }
    }
}

impl ClientStore for CompositeClientStore {
    fn get_client(&self, client_id: &str) -> Option<OAuthClient> {
        self.static_store
            .get_client(client_id)
            .or_else(|| self.dynamic_store.get_client(client_id))
    }

    fn register_client(&self, client: &OAuthClient) -> Result<(), Error> {
        self.dynamic_store.register_client(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::oidc::file_client_store::FileClientStore;
    use crate::application::oidc_app::tests::TestRepositories;

    #[test]
    fn registration_writes_to_dynamic_store_and_preserves_static_client_priority() {
        let static_store = Arc::new(FileClientStore::from_str(
            "clients:\n  - id: static-client\n    secret: static-secret\n    redirect_uris: [https://example.com/callback]\n",
        ).unwrap());
        let dynamic_store = Arc::new(TestRepositories::default());
        let store = CompositeClientStore::new(static_store.clone(), dynamic_store.clone());
        let client = OAuthClient {
            client_id: "dynamic-client".to_string(),
            client_secret: None,
            require_pkce: true,
            ..static_store.get_client("static-client").unwrap()
        };
        store.register_client(&client).unwrap();
        assert!(static_store.get_client(&client.client_id).is_none());
        assert!(dynamic_store.get_client(&client.client_id).is_some());
        assert!(store.get_client(&client.client_id).unwrap().require_pkce);

        // Даже при совпадении идентификаторов клиент из YAML имеет приоритет.
        store
            .register_client(&OAuthClient {
                client_id: "static-client".to_string(),
                ..client
            })
            .unwrap();
        assert!(
            dynamic_store
                .get_client("static-client")
                .unwrap()
                .client_secret
                .is_none()
        );
        assert_eq!(
            store
                .get_client("static-client")
                .unwrap()
                .client_secret
                .as_deref(),
            Some("static-secret")
        );
        assert!(store.get_client("unknown").is_none());
    }
}
