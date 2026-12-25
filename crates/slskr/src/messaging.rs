//! Private conversations and live room messaging.

pub mod conversations;
pub mod rooms;

pub fn routes() -> crate::http::Routes {
    conversations::routes().merge(rooms::routes())
}
