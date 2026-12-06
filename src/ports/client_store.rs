// Trait для хранилища OAuth-клиентов (конфиг-файл и/или БД)

use crate::ports::{entities::OAuthClient, error::Error};

pub trait ClientStore: Send + Sync {
    /// Получить клиента по client_id
    fn get_client(&self, client_id: &str) -> Option<OAuthClient>;

    /// Сохранить динамически зарегистрированного клиента (RFC 7591)
    fn register_client(&self, client: &OAuthClient) -> Result<(), Error>;
}
