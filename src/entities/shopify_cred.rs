//! A Shopify store's credentials (sealed with `crypto`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "shopify_cred")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    /// Who connected it; cleared if that user is deleted.
    pub user_id: Option<String>,
    pub marketplace_id: String,
    pub shop_domain: String,
    pub access_token_enc: Option<Vec<u8>>,
    pub is_active: bool,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub client_id: Option<String>,
    pub client_secret_enc: Option<Vec<u8>>,
    pub access_token_expires_at: Option<DateTimeUtc>,
    pub refresh_token_enc: Option<Vec<u8>>,
    pub refresh_token_expires_at: Option<DateTimeUtc>,
    pub scopes: Option<String>,
    pub auth_status: String,
    pub is_mock: bool,
    pub org_id: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
