// Trait для репозитория refresh tokens (ротация при каждом использовании)

use crate::ports::{entities::RefreshToken, error::Error};

pub trait RefreshTokenRepository: Send + Sync {
    /// Сохранить refresh token
    fn create(&self, token: &RefreshToken) -> Result<(), Error>;

    /// Атомарно извлечь и удалить токен по хэшу (одноразовое использование);
    /// истёкший или отсутствующий → InvalidGrant
    fn take(&self, token_hash: &str) -> Result<RefreshToken, Error>;
}
