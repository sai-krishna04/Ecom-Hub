//! One attempt of one marketplace request, secrets and personal data removed.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "marketplace_request_log")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    pub created_at: DateTimeUtc,
    pub marketplace: String,
    pub user_id: Option<String>,
    pub operation: Option<String>,
    pub group_id: Option<String>,
    pub attempt: i32,
    pub method: String,
    pub url: String,
    pub request_headers: Json,
    pub request_body: Option<String>,
    pub status: Option<i32>,
    pub response_headers: Option<Json>,
    pub response_body: Option<String>,
    pub error: Option<String>,
    pub duration_ms: i32,
    pub org_id: Option<String>,
    pub seller_id: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
