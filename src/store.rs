//! 订阅与直播状态的关系数据库读写。
//!
//! 群订阅与私聊订阅分表保存：群订阅按 `platform + instance + bot + group_id + uid`
//! 唯一，私聊订阅按用户唯一，二者共用同一张 UP 主状态表。
//! 所有查询使用 SDK 统一的 `$n` 占位符，由宿主自动适配 PostgreSQL 与 SQLite。

use nuono_plugin::db::Database;
use nuono_plugin::prelude::*;
use nuono_plugin::serde_json::Value;
use nuono_plugin::{PluginSqlValue, RuntimeBotRoute, RuntimeMessageTarget};

pub const GROUP_TABLE: &str = "bilibili_live_subscription";
pub const PRIVATE_TABLE: &str = "bilibili_live_private_subscription";
pub const STATUS_TABLE: &str = "bilibili_live_up_status";

/// 订阅归属的会话：群聊或与单个用户的私聊。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriptionScope {
    Group(String),
    Private(String),
}

impl SubscriptionScope {
    /// 会话对应的原生 ID。
    pub fn id(&self) -> &str {
        match self {
            Self::Group(id) | Self::Private(id) => id,
        }
    }

    /// 会话对应的跨平台推送目标。
    pub fn target(&self, route: &RuntimeBotRoute) -> RuntimeMessageTarget {
        match self {
            Self::Group(id) => RuntimeMessageTarget::group(route.clone(), id.clone()),
            Self::Private(id) => RuntimeMessageTarget::private(route.clone(), id.clone()),
        }
    }

    /// 用于提示文案的称呼，如「本群」「你」。
    pub fn noun(&self) -> &'static str {
        match self {
            Self::Group(_) => "本群",
            Self::Private(_) => "你",
        }
    }

    fn is_private(&self) -> bool {
        matches!(self, Self::Private(_))
    }

    fn table(&self) -> &'static str {
        match self {
            Self::Group(_) => GROUP_TABLE,
            Self::Private(_) => PRIVATE_TABLE,
        }
    }

    fn column(&self) -> &'static str {
        match self {
            Self::Group(_) => "group_id",
            Self::Private(_) => "user_id",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub platform: String,
    pub instance_id: String,
    pub bot_self_id: String,
    pub scope: SubscriptionScope,
    pub uid: String,
    pub uname: String,
    pub added_by: String,
    pub created_at_ms: i64,
}

impl Subscription {
    pub fn route(&self) -> RuntimeBotRoute {
        RuntimeBotRoute::new(
            self.platform.clone(),
            self.instance_id.clone(),
            self.bot_self_id.clone(),
        )
    }

    /// 定时推送使用的跨平台目标。
    pub fn target(&self) -> RuntimeMessageTarget {
        match &self.scope {
            SubscriptionScope::Group(id) => RuntimeMessageTarget::group(self.route(), id.clone()),
            SubscriptionScope::Private(id) => {
                RuntimeMessageTarget::private(self.route(), id.clone())
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpStatus {
    pub uid: String,
    pub live_status: i64,
    pub session_key: String,
    pub uname: String,
    pub title: String,
    pub room_id: String,
    pub cover: String,
    pub area_parent: String,
    pub area: String,
    pub live_since_ms: i64,
    pub last_notify_ms: i64,
    pub updated_at_ms: i64,
}

pub async fn list_subscriptions(
    db: &Database,
    route: &RuntimeBotRoute,
    scope: &SubscriptionScope,
) -> NuonoResult<Vec<Subscription>> {
    let sql = format!(
        "SELECT platform, instance_id, bot_self_id, {} AS scope_id, uid, uname, added_by, \
                created_at_ms \
         FROM {} \
         WHERE platform=$1 AND instance_id=$2 AND bot_self_id=$3 AND {}=$4 \
         ORDER BY created_at_ms, uid",
        scope.column(),
        scope.table(),
        scope.column()
    );
    let rows = db
        .query_rows(
            &sql,
            vec![
                PluginSqlValue::Text(route.platform.clone()),
                PluginSqlValue::Text(route.instance_id.clone()),
                PluginSqlValue::Text(route.bot_self_id.clone()),
                PluginSqlValue::Text(scope.id().to_owned()),
            ],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| subscription_from_row(row, scope.is_private()))
        .collect())
}

pub async fn find_subscription(
    db: &Database,
    route: &RuntimeBotRoute,
    scope: &SubscriptionScope,
    uid: &str,
) -> NuonoResult<Option<Subscription>> {
    let sql = format!(
        "SELECT platform, instance_id, bot_self_id, {} AS scope_id, uid, uname, added_by, \
                created_at_ms \
         FROM {} \
         WHERE platform=$1 AND instance_id=$2 AND bot_self_id=$3 AND {}=$4 AND uid=$5",
        scope.column(),
        scope.table(),
        scope.column()
    );
    let rows = db
        .query_rows(
            &sql,
            vec![
                PluginSqlValue::Text(route.platform.clone()),
                PluginSqlValue::Text(route.instance_id.clone()),
                PluginSqlValue::Text(route.bot_self_id.clone()),
                PluginSqlValue::Text(scope.id().to_owned()),
                PluginSqlValue::Text(uid.to_owned()),
            ],
        )
        .await?;
    Ok(rows
        .first()
        .map(|row| subscription_from_row(row, scope.is_private())))
}

pub async fn insert_subscription(
    db: &Database,
    route: &RuntimeBotRoute,
    scope: &SubscriptionScope,
    uid: &str,
    uname: &str,
    added_by: &str,
    created_at_ms: i64,
) -> NuonoResult<()> {
    let sql = format!(
        "INSERT INTO {} \
         (platform, instance_id, bot_self_id, {}, uid, uname, added_by, created_at_ms) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        scope.table(),
        scope.column()
    );
    db.execute(
        &sql,
        vec![
            PluginSqlValue::Text(route.platform.clone()),
            PluginSqlValue::Text(route.instance_id.clone()),
            PluginSqlValue::Text(route.bot_self_id.clone()),
            PluginSqlValue::Text(scope.id().to_owned()),
            PluginSqlValue::Text(uid.to_owned()),
            PluginSqlValue::Text(uname.to_owned()),
            PluginSqlValue::Text(added_by.to_owned()),
            PluginSqlValue::Integer(created_at_ms),
        ],
    )
    .await?;
    Ok(())
}

pub async fn delete_subscription(
    db: &Database,
    route: &RuntimeBotRoute,
    scope: &SubscriptionScope,
    uid: &str,
) -> NuonoResult<bool> {
    let sql = format!(
        "DELETE FROM {} \
         WHERE platform=$1 AND instance_id=$2 AND bot_self_id=$3 AND {}=$4 AND uid=$5",
        scope.table(),
        scope.column()
    );
    let affected = db
        .execute(
            &sql,
            vec![
                PluginSqlValue::Text(route.platform.clone()),
                PluginSqlValue::Text(route.instance_id.clone()),
                PluginSqlValue::Text(route.bot_self_id.clone()),
                PluginSqlValue::Text(scope.id().to_owned()),
                PluginSqlValue::Text(uid.to_owned()),
            ],
        )
        .await?;
    Ok(affected > 0)
}

pub async fn delete_scope_subscriptions(
    db: &Database,
    route: &RuntimeBotRoute,
    scope: &SubscriptionScope,
) -> NuonoResult<Vec<Subscription>> {
    let subscriptions = list_subscriptions(db, route, scope).await?;
    if subscriptions.is_empty() {
        return Ok(subscriptions);
    }

    let sql = format!(
        "DELETE FROM {} \
         WHERE platform=$1 AND instance_id=$2 AND bot_self_id=$3 AND {}=$4",
        scope.table(),
        scope.column()
    );
    db.execute(
        &sql,
        vec![
            PluginSqlValue::Text(route.platform.clone()),
            PluginSqlValue::Text(route.instance_id.clone()),
            PluginSqlValue::Text(route.bot_self_id.clone()),
            PluginSqlValue::Text(scope.id().to_owned()),
        ],
    )
    .await?;
    Ok(subscriptions)
}

pub async fn all_uids(db: &Database) -> NuonoResult<Vec<String>> {
    let rows = db
        .query_rows(
            "SELECT uid FROM bilibili_live_subscription \
             UNION \
             SELECT uid FROM bilibili_live_private_subscription \
             ORDER BY uid",
            Vec::new(),
        )
        .await?;
    Ok(rows.iter().map(|row| text(row, "uid")).collect())
}

pub async fn subscriptions_for_uid(db: &Database, uid: &str) -> NuonoResult<Vec<Subscription>> {
    let mut subscriptions = query_scope_for_uid(db, GROUP_TABLE, "group_id", false, uid).await?;
    subscriptions.extend(query_scope_for_uid(db, PRIVATE_TABLE, "user_id", true, uid).await?);
    Ok(subscriptions)
}

async fn query_scope_for_uid(
    db: &Database,
    table: &str,
    column: &str,
    is_private: bool,
    uid: &str,
) -> NuonoResult<Vec<Subscription>> {
    let sql = format!(
        "SELECT platform, instance_id, bot_self_id, {column} AS scope_id, uid, uname, added_by, \
                created_at_ms \
         FROM {table} WHERE uid=$1 \
         ORDER BY platform, instance_id, bot_self_id, scope_id"
    );
    let rows = db
        .query_rows(&sql, vec![PluginSqlValue::Text(uid.to_owned())])
        .await?;
    Ok(rows
        .iter()
        .map(|row| subscription_from_row(row, is_private))
        .collect())
}

pub async fn has_any_subscription(db: &Database, uid: &str) -> NuonoResult<bool> {
    Ok(!subscriptions_for_uid(db, uid).await?.is_empty())
}

pub async fn status_for(db: &Database, uid: &str) -> NuonoResult<Option<UpStatus>> {
    let rows = db
        .query_rows(
            "SELECT uid, live_status, session_key, uname, title, room_id, cover, \
                    area_parent, area, live_since_ms, last_notify_ms, updated_at_ms \
             FROM bilibili_live_up_status WHERE uid=$1",
            vec![PluginSqlValue::Text(uid.to_owned())],
        )
        .await?;
    Ok(rows.first().map(status_from_row))
}

pub async fn save_status(db: &Database, status: &UpStatus) -> NuonoResult<()> {
    let exists = status_for(db, &status.uid).await?.is_some();
    let values = vec![
        PluginSqlValue::Text(status.session_key.clone()),
        PluginSqlValue::Text(status.uname.clone()),
        PluginSqlValue::Text(status.title.clone()),
        PluginSqlValue::Text(status.room_id.clone()),
        PluginSqlValue::Text(status.cover.clone()),
        PluginSqlValue::Text(status.area_parent.clone()),
        PluginSqlValue::Text(status.area.clone()),
        PluginSqlValue::Integer(status.live_since_ms),
        PluginSqlValue::Integer(status.last_notify_ms),
        PluginSqlValue::Integer(status.updated_at_ms),
        PluginSqlValue::Integer(status.live_status),
        PluginSqlValue::Text(status.uid.clone()),
    ];
    if exists {
        db.execute(
            "UPDATE bilibili_live_up_status SET \
             session_key=$1, uname=$2, title=$3, room_id=$4, cover=$5, area_parent=$6, \
             area=$7, live_since_ms=$8, last_notify_ms=$9, updated_at_ms=$10, live_status=$11 \
             WHERE uid=$12",
            values,
        )
        .await?;
    } else {
        db.execute(
            "INSERT INTO bilibili_live_up_status \
             (session_key, uname, title, room_id, cover, area_parent, area, live_since_ms, \
              last_notify_ms, updated_at_ms, live_status, uid) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            values,
        )
        .await?;
    }
    Ok(())
}

pub async fn delete_status(db: &Database, uid: &str) -> NuonoResult<()> {
    db.execute(
        "DELETE FROM bilibili_live_up_status WHERE uid=$1",
        vec![PluginSqlValue::Text(uid.to_owned())],
    )
    .await?;
    Ok(())
}

/// 统计订阅关系总数（群 + 私聊）。
///
/// 聚合列在宿主 `query_rows` 的 JSON 投影中不可见，因此这里读取行再由 Rust 计数。
pub async fn count_subscriptions(db: &Database) -> NuonoResult<i64> {
    let rows = db
        .query_rows(
            "SELECT uid FROM bilibili_live_subscription \
             UNION ALL \
             SELECT uid FROM bilibili_live_private_subscription",
            Vec::new(),
        )
        .await?;
    Ok(rows.len() as i64)
}

/// 统计被订阅的不同 UP 主数量（群 + 私聊去重）。
pub async fn count_uids(db: &Database) -> NuonoResult<i64> {
    Ok(all_uids(db).await?.len() as i64)
}

fn subscription_from_row(row: &Value, is_private: bool) -> Subscription {
    let id = text(row, "scope_id");
    let scope = if is_private {
        SubscriptionScope::Private(id)
    } else {
        SubscriptionScope::Group(id)
    };
    Subscription {
        platform: text(row, "platform"),
        instance_id: text(row, "instance_id"),
        bot_self_id: text(row, "bot_self_id"),
        scope,
        uid: text(row, "uid"),
        uname: text(row, "uname"),
        added_by: text(row, "added_by"),
        created_at_ms: integer(row, "created_at_ms"),
    }
}

fn status_from_row(row: &Value) -> UpStatus {
    UpStatus {
        uid: text(row, "uid"),
        live_status: integer(row, "live_status"),
        session_key: text(row, "session_key"),
        uname: text(row, "uname"),
        title: text(row, "title"),
        room_id: text(row, "room_id"),
        cover: text(row, "cover"),
        area_parent: text(row, "area_parent"),
        area: text(row, "area"),
        live_since_ms: integer(row, "live_since_ms"),
        last_notify_ms: integer(row, "last_notify_ms"),
        updated_at_ms: integer(row, "updated_at_ms"),
    }
}

fn text(row: &Value, key: &str) -> String {
    match row.get(key) {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Number(value)) => value.to_string(),
        _ => String::new(),
    }
}

fn integer(row: &Value, key: &str) -> i64 {
    match row.get(key) {
        Some(Value::Number(value)) => value.as_i64().unwrap_or(0),
        Some(Value::String(value)) => value.parse().unwrap_or(0),
        _ => 0,
    }
}
