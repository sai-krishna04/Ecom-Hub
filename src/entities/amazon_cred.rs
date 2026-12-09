//! An Amazon seller account's SP-API credentials (sealed with `crypto`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "amazon_cred")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    /// Who connected it; cleared if that user is deleted.
    pub user_id: Option<String>,
    pub marketplace_id: String,
    pub seller_id: String,
    pub region: String,
    pub client_id: String,
    pub client_secret_enc: Vec<u8>,
    pub refresh_token_enc: Vec<u8>,
    pub access_token_enc: Option<Vec<u8>>,
    pub access_token_expires_at: Option<DateTimeUtc>,
    pub is_active: bool,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub amazon_marketplace_ids: Vec<String>,
    pub org_id: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
