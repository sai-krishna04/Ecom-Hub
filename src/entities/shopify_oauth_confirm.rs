//! An approved Shopify authorization awaiting the browser's confirmation.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "shopify_oauth_confirm")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub confirm_hash: Vec<u8>,
    pub user_id: String,
    pub shop_domain: String,
    pub code_enc: Vec<u8>,
    pub expires_at: DateTimeUtc,
    pub created_at: DateTimeUtc,
    pub org_id: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
