use serde::{Deserialize, Serialize};

es_entity::entity_id! { NotificationId }

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationStatus {
    #[default]
    Unread,
    Read,
    Dismissed,
}
