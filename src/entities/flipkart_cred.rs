//! A Flipkart seller account's API application (sealed with `crypto`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "flipkart_cred")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    /// Who connected it; cleared if that user is deleted.
    pub user_id: Option<String>,
    pub marketplace_id: String,
    pub seller_id: String,
    pub app_id: String,
    pub app_secret_enc: Vec<u8>,
    pub access_token_enc: Option<Vec<u8>>,
    pub access_token_expires_at: Option<DateTimeUtc>,
    pub is_active: bool,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub org_id: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
