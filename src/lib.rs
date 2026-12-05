//! B 站直播推送插件：订阅 UP 主，定时检查开播/下播并通过宿主消息通道推送。
//!
//! 订阅关系与直播状态保存在宿主数据库（PostgreSQL / SQLite 双后端），
//! 命令采用自然语言形式（`订阅up123`、`取消订阅up123` 等）。

mod api;
mod config;
mod store;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nuono_plugin::db::PluginMigrationForBackend;
use nuono_plugin::prelude::*;
use nuono_plugin::permission::resolve_chat_level;
use nuono_plugin::tracing;
use nuono_plugin::{
    ActorPermission, PluginStatusMetric, PluginStatusRequest, RuntimeBotRoute,
    RuntimeMessageTarget, RuntimeTargetKind, Schedule, ScheduledTask,
};

use api::{HttpLiveStatusSource, LiveInfo, now_ms};
use config::Config;
use store::{SubscriptionScope, UpStatus};

const PLUGIN_ID: &str = "bilibili-live";
const DEFAULT_USAGE: &str = "订阅up123456";

const SUBSCRIPTION_PG: &str = "\
CREATE TABLE IF NOT EXISTS bilibili_live_subscription (
    platform TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    bot_self_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    uid TEXT NOT NULL,
    uname TEXT NOT NULL DEFAULT '',
    added_by TEXT NOT NULL DEFAULT '',
    created_at_ms BIGINT NOT NULL,
    PRIMARY KEY (platform, instance_id, bot_self_id, group_id, uid)
)";

const SUBSCRIPTION_SQLITE: &str = "\
CREATE TABLE IF NOT EXISTS bilibili_live_subscription (
    platform TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    bot_self_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    uid TEXT NOT NULL,
    uname TEXT NOT NULL DEFAULT '',
    added_by TEXT NOT NULL DEFAULT '',
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (platform, instance_id, bot_self_id, group_id, uid)
) STRICT";

const PRIVATE_SUBSCRIPTION_PG: &str = "\
CREATE TABLE IF NOT EXISTS bilibili_live_private_subscription (
    platform TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    bot_self_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    uid TEXT NOT NULL,
    uname TEXT NOT NULL DEFAULT '',
    added_by TEXT NOT NULL DEFAULT '',
    created_at_ms BIGINT NOT NULL,
    PRIMARY KEY (platform, instance_id, bot_self_id, user_id, uid)
)";

const PRIVATE_SUBSCRIPTION_SQLITE: &str = "\
CREATE TABLE IF NOT EXISTS bilibili_live_private_subscription (
    platform TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    bot_self_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    uid TEXT NOT NULL,
    uname TEXT NOT NULL DEFAULT '',
    added_by TEXT NOT NULL DEFAULT '',
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (platform, instance_id, bot_self_id, user_id, uid)
) STRICT";

const STATUS_PG: &str = "\
CREATE TABLE IF NOT EXISTS bilibili_live_up_status (
    uid TEXT PRIMARY KEY,
    live_status BIGINT NOT NULL,
    session_key TEXT NOT NULL,
    uname TEXT NOT NULL DEFAULT '',
    title TEXT NOT NULL DEFAULT '',
    room_id TEXT NOT NULL DEFAULT '',
    cover TEXT NOT NULL DEFAULT '',
    area_parent TEXT NOT NULL DEFAULT '',
    area TEXT NOT NULL DEFAULT '',
    live_since_ms BIGINT NOT NULL,
    last_notify_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL
)";

const STATUS_SQLITE: &str = "\
CREATE TABLE IF NOT EXISTS bilibili_live_up_status (
    uid TEXT PRIMARY KEY,
    live_status INTEGER NOT NULL,
    session_key TEXT NOT NULL,
    uname TEXT NOT NULL DEFAULT '',
    title TEXT NOT NULL DEFAULT '',
    room_id TEXT NOT NULL DEFAULT '',
    cover TEXT NOT NULL DEFAULT '',
    area_parent TEXT NOT NULL DEFAULT '',
    area TEXT NOT NULL DEFAULT '',
    live_since_ms INTEGER NOT NULL,
    last_notify_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
) STRICT";

/// 插件入口。
#[derive(Default)]
pub struct BilibiliLivePlugin;

struct AppState {
    ctx: PluginContext,
    config: LiveConfig<Config>,
    checking: AtomicBool,
    provider: Arc<HttpLiveStatusSource>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckSummary {
    pub skipped: bool,
    pub checked: usize,
    pub live_detected: usize,
    pub offline_detected: usize,
    pub live_notified: usize,
    pub offline_notified: usize,
}

#[async_trait]
impl Plugin for BilibiliLivePlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new(
            PLUGIN_ID,
            env!("CARGO_PKG_VERSION"),
            "订阅 B 站 UP 主开播提醒，定时检查并推送到群聊",
        )
        .display_name("B站直播推送")
        .area(PluginArea::All)
        .config::<Config>()
        .migrations(vec![
            PluginMigrationForBackend {
                version: 1,
                description: "创建 B 站直播订阅表".into(),
                pg_sql: SUBSCRIPTION_PG.into(),
                sqlite_sql: SUBSCRIPTION_SQLITE.into(),
            },
            PluginMigrationForBackend {
                version: 2,
                description: "创建 B 站直播状态表".into(),
                pg_sql: STATUS_PG.into(),
                sqlite_sql: STATUS_SQLITE.into(),
            },
            PluginMigrationForBackend {
                version: 3,
                description: "创建 B 站私聊直播订阅表".into(),
                pg_sql: PRIVATE_SUBSCRIPTION_PG.into(),
                sqlite_sql: PRIVATE_SUBSCRIPTION_SQLITE.into(),
            },
        ])
        .database_tables([
            store::GROUP_TABLE,
            store::PRIVATE_TABLE,
            store::STATUS_TABLE,
        ])
    }

    async fn mount(&self, ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        let config = ctx.live_config::<Config>()?;
        let provider = Arc::new(HttpLiveStatusSource::new(ctx.http().clone()));
        let state = Arc::new(AppState {
            ctx,
            config,
            checking: AtomicBool::new(false),
            provider,
        });

        // 订阅权限由插件设置决定，静态声明放行到「所有人」，实际门槛由分组守卫按配置校验。
        let manage = CommandGroup::with_state(state.clone())
            .group("直播订阅")
            .guard(guard_fn(|ctx, state: &Arc<AppState>| {
                let event = ctx.event().raw().clone();
                let bot = ctx.bot().clone();
                let state = state.clone();
                async move { check_manage_permission(&bot, &state, &event).await }
            }))
            .command_with("订阅", subscribe, |command| {
                command
                    .display_name("订阅 UP 主")
                    .description("校验插件「订阅权限」设置")
                    .usage(DEFAULT_USAGE)
                    .match_type(TriggerType::Prefix)
            })
            .command_with("取消订阅", unsubscribe, |command| {
                command
                    .display_name("取消订阅 UP 主")
                    .description("校验插件「订阅权限」设置")
                    .usage("取消订阅up123456")
                    .match_type(TriggerType::Prefix)
                    .aliases(["退订"])
            });

        let others = CommandGroup::with_state(state.clone())
            .group("直播订阅")
            .command_with("直播订阅列表", list_subscriptions, |command| {
                command
                    .display_name("订阅列表")
                    .aliases(["直播订阅", "我的直播订阅"])
                    .usage("直播订阅列表")
            });

        Ok(MountedPlugin::new()
            .with_group(manage)
            .with_group(others)
            .with_lifecycle(LiveLifecycle {
                state,
                watch: None,
            }))
    }
}

register_plugin!(BilibiliLivePlugin);

/// 当前事件所在平台是否应使用 Markdown 回复。
fn reply_markdown(event: &EventSnapshot) -> bool {
    api::event_supports_markdown(&event.raw)
}

/// 发送一条会话回复：QQ 平台优先生成原生 Markdown，失败时回退纯文本。
async fn reply(bot: &Bot, markdown: bool, text: impl Into<String>) -> NuonoResult<()> {
    let text = text.into();
    if markdown {
        match bot.send_markdown(text.clone()).await {
            Ok(()) => return Ok(()),
            Err(error) => tracing::warn!(%error, "Markdown 回复发送失败，回退纯文本"),
        }
    }
    bot.send(text).await
}

/// 按插件「订阅权限」设置校验订阅/退订的调用者。
async fn check_manage_permission(
    bot: &Bot,
    state: &AppState,
    event: &Value,
) -> std::result::Result<(), CommandRejection> {
    // 私聊订阅只影响订阅者本人，不受群管理设置限制。
    let is_private = event.get("message_type").and_then(Value::as_str) == Some("private");
    let required = if is_private {
        PermissionLevel::Everyone
    } else {
        state.config.snapshot()?.manage_level()
    };
    if required == PermissionLevel::Everyone {
        return Ok(());
    }
    let actor = match state.ctx.permission_manager().try_evaluate(event).await {
        Ok(actor) => actor,
        Err(error) => {
            // 权限表暂时不可用时退回事件自带的群角色，避免把管理员误判为普通成员。
            tracing::warn!(%error, "读取聊天权限失败，回退到事件中的群角色");
            let role = event
                .get("sender")
                .and_then(|sender| sender.get("role"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            ActorPermission::Allowed(resolve_chat_level(
                (!role.is_empty()).then_some(role),
                None,
            ))
        }
    };
    if actor.has_permission(required) {
        return Ok(());
    }
    let hint = if required == PermissionLevel::GroupOwner {
        "只有群主"
    } else {
        "只有群管理员或群主"
    };
    let markdown = api::event_supports_markdown(event);
    reply(
        bot,
        markdown,
        format!("⚠️ {hint}可以管理直播订阅，可在插件设置「订阅权限」中调整"),
    )
    .await?;
    Err(CommandRejection::Silent)
}

async fn subscribe(
    bot: Bot,
    event: EventSnapshot,
    RawArgs(args): RawArgs,
    SenderId(sender): SenderId,
    CmdState(state): CmdState<Arc<AppState>>,
) -> CommandResult {
    let markdown = reply_markdown(&event);
    let Some(uid) = api::parse_uid(&args) else {
        reply(
            &bot,
            markdown,
            format!("格式错误，正确格式：{DEFAULT_USAGE}"),
        )
        .await?;
        return Ok(());
    };
    let (route, scope) = match conversation_scope(&event) {
        Ok(target) => target,
        Err(rejection) => return Err(rejection),
    };
    let db = state.ctx.db();

    if let Some(existing) = store::find_subscription(db, &route, &scope, &uid).await? {
        let live_text = match store::status_for(db, &uid).await? {
            Some(status) if status.live_status == 1 => "🔴 直播中",
            _ => "未开播",
        };
        let uname = display_name(&existing.uname, &uid);
        reply(
            &bot,
            markdown,
            api::notice(
                markdown,
                "⚠️ 已订阅",
                &[
                    ("主播", uname.as_str()),
                    ("UID", uid.as_str()),
                    ("当前状态", live_text),
                ],
                Some("无需重复订阅"),
            ),
        )
        .await?;
        return Ok(());
    }

    let info = match state.provider.fetch(std::slice::from_ref(&uid), 1).await {
        Ok(mut statuses) => match statuses.remove(&uid) {
            Some(info) => info,
            None => {
                reply(
                    &bot,
                    markdown,
                    format!("⚠️ 未找到 UID 为 {uid} 的 UP 主，请检查 UID 是否正确"),
                )
                .await?;
                return Ok(());
            }
        },
        Err(error) => {
            tracing::warn!(%error, uid = %uid, "查询 B 站直播信息失败");
            reply(&bot, markdown, "❌ 获取直播信息失败，请稍后再试").await?;
            return Ok(());
        }
    };

    store::insert_subscription(db, &route, &scope, &uid, &info.uname, &sender, now_ms()).await?;

    // 以订阅瞬间的状态作为基线，避免下一轮检查对同一场直播重复提醒；
    // 若该 UP 已有全局状态，只对本次新订阅的会话补发一次当前直播。
    let target = scope.target(&route);
    // 被动回复只能用消息 ID；QQ 会拒绝 `event_id`（40034027）。
    let reply_message_id = event.raw.get("message_id").and_then(Value::as_str);
    match store::status_for(db, &uid).await? {
        None => {
            let baseline = baseline_status(&info, now_ms());
            store::save_status(db, &baseline).await?;
            if info.is_live() {
                let cover = live_cover(&state.ctx, &route.platform, &baseline).await;
                send_live_card(
                    db,
                    &bot,
                    &target,
                    &scope,
                    &baseline,
                    cover.as_deref(),
                    reply_message_id,
                )
                .await?;
            }
        }
        Some(status) if info.is_live() && status.session_key == info.session_key() => {
            let cover = live_cover(&state.ctx, &route.platform, &status).await;
            send_live_card(
                db,
                &bot,
                &target,
                &scope,
                &status,
                cover.as_deref(),
                reply_message_id,
            )
            .await?;
        }
        Some(_) => {}
    }

    let live_text = if info.is_live() { "直播中" } else { "未开播" };
    let uname = display_name(&info.uname, &uid);
    reply(
        &bot,
        markdown,
        api::notice(
            markdown,
            "✅ 订阅成功",
            &[
                ("主播", uname.as_str()),
                ("UID", uid.as_str()),
                ("当前状态", live_text),
            ],
            None,
        ),
    )
    .await?;
    Ok(())
}

async fn unsubscribe(
    bot: Bot,
    event: EventSnapshot,
    RawArgs(args): RawArgs,
    CmdState(state): CmdState<Arc<AppState>>,
) -> CommandResult {
    let markdown = reply_markdown(&event);
    let Some(uid) = api::parse_uid(&args) else {
        reply(&bot, markdown, "格式错误，正确格式：取消订阅up123456").await?;
        return Ok(());
    };
    let (route, scope) = conversation_scope(&event)?;
    let db = state.ctx.db();

    let Some(subscription) = store::find_subscription(db, &route, &scope, &uid).await? else {
        reply(
            &bot,
            markdown,
            format!("⚠️ {}未订阅 UID：{uid}", scope.noun()),
        )
        .await?;
        return Ok(());
    };
    store::delete_subscription(db, &route, &scope, &uid).await?;
    if !store::has_any_subscription(db, &uid).await? {
        store::delete_status(db, &uid).await?;
    }

    let uname = display_name(&subscription.uname, &uid);
    reply(
        &bot,
        markdown,
        api::notice(
            markdown,
            "✅ 已取消订阅",
            &[("主播", uname.as_str()), ("UID", uid.as_str())],
            None,
        ),
    )
    .await?;
    Ok(())
}

async fn list_subscriptions(
    bot: Bot,
    event: EventSnapshot,
    CmdState(state): CmdState<Arc<AppState>>,
) -> CommandResult {
    let markdown = reply_markdown(&event);
    let (route, scope) = conversation_scope(&event)?;
    let subscriptions = store::list_subscriptions(state.ctx.db(), &route, &scope).await?;
    if subscriptions.is_empty() {
        reply(
            &bot,
            markdown,
            format!(
                "📺 {}暂无直播订阅，发送「订阅up123456」即可订阅",
                scope.noun()
            ),
        )
        .await?;
        return Ok(());
    }

    let uids: Vec<String> = subscriptions
        .iter()
        .map(|subscription| subscription.uid.clone())
        .collect();
    let statuses = match state.provider.fetch(&uids, 50).await {
        Ok(statuses) => statuses,
        Err(error) => {
            tracing::warn!(%error, "查询订阅列表状态失败");
            Default::default()
        }
    };

    let title = if scope.noun() == "本群" {
        "本群直播订阅列表"
    } else {
        "我的直播订阅"
    };
    let heading = format!("{title}（{}）", subscriptions.len());
    let mut lines = vec![if markdown {
        format!("**{heading}**")
    } else {
        heading
    }];
    for (index, subscription) in subscriptions.iter().enumerate() {
        let info = statuses.get(&subscription.uid);
        let name = info
            .map(|info| info.uname.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| display_name(&subscription.uname, &subscription.uid));
        let live_text = match info {
            Some(info) if info.is_live() => "🔴 直播中",
            Some(_) => "未开播",
            None => "未知",
        };
        let item = format!(
            "{}. {}（UID:{}）- {}",
            index + 1,
            name,
            subscription.uid,
            live_text
        );
        lines.push(if markdown {
            format!("> {item}")
        } else {
            item
        });
    }
    reply(&bot, markdown, lines.join("\n")).await?;
    Ok(())
}

/// 解析当前会话的推送目标：群聊或私聊。
fn conversation_scope(
    event: &EventSnapshot,
) -> Result<(RuntimeBotRoute, SubscriptionScope), CommandRejection> {
    let target = event
        .as_event()
        .message_target()
        .map_err(|_| CommandRejection::reply("该指令仅支持在群聊或私聊中使用"))?;
    match &target.kind {
        RuntimeTargetKind::Group { group_id } => {
            Ok((target.route, SubscriptionScope::Group(group_id.clone())))
        }
        RuntimeTargetKind::Private { user_id } => {
            Ok((target.route, SubscriptionScope::Private(user_id.clone())))
        }
        _ => Err(CommandRejection::reply("该指令仅支持在群聊或私聊中使用")),
    }
}

async fn run_check(state: &AppState) -> NuonoResult<CheckSummary> {
    if state
        .checking
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(CheckSummary {
            skipped: true,
            ..Default::default()
        });
    }
    let result = async {
        let settings = state.config.snapshot()?;
        check_once(&state.ctx, &state.provider, &settings).await
    }
    .await;
    state.checking.store(false, Ordering::Release);
    result
}

async fn check_once(
    ctx: &PluginContext,
    provider: &HttpLiveStatusSource,
    settings: &Config,
) -> NuonoResult<CheckSummary> {
    let uids = store::all_uids(ctx.db()).await?;
    let mut summary = CheckSummary {
        checked: uids.len(),
        ..Default::default()
    };
    if uids.is_empty() {
        return Ok(summary);
    }

    let statuses = provider.fetch(&uids, settings.batch_size as usize).await?;
    let now = now_ms();
    let mut live_notices: Vec<UpStatus> = Vec::new();
    let mut offline_notices: Vec<(UpStatus, i64)> = Vec::new();

    for uid in &uids {
        let Some(info) = statuses.get(uid) else {
            continue;
        };
        let previous = store::status_for(ctx.db(), uid).await?;
        let is_live = info.is_live();
        let session_key = info.session_key();
        let previous_live = previous
            .as_ref()
            .is_some_and(|status| status.live_status == 1);
        let live_detected = is_live
            && previous
                .as_ref()
                .is_none_or(|status| status.session_key != session_key);
        let live_since_ms = if is_live {
            if live_detected {
                info.live_since_ms()
            } else {
                previous
                    .as_ref()
                    .map(|status| status.live_since_ms)
                    .unwrap_or(0)
            }
        } else {
            0
        };

        let record = UpStatus {
            uid: uid.clone(),
            live_status: i64::from(is_live),
            session_key,
            uname: fallback(&info.uname, previous.as_ref().map(|status| &status.uname)),
            title: info.title.clone(),
            room_id: fallback(&info.room_id, previous.as_ref().map(|status| &status.room_id)),
            cover: fallback(
                &api::normalize_cover(&info.cover),
                previous.as_ref().map(|status| &status.cover),
            ),
            area_parent: fallback(
                &info.area_parent,
                previous.as_ref().map(|status| &status.area_parent),
            ),
            area: fallback(&info.area, previous.as_ref().map(|status| &status.area)),
            live_since_ms,
            last_notify_ms: if live_detected {
                now
            } else {
                previous
                    .as_ref()
                    .map(|status| status.last_notify_ms)
                    .unwrap_or(0)
            },
            updated_at_ms: now,
        };
        store::save_status(ctx.db(), &record).await?;

        if live_detected {
            summary.live_detected += 1;
            live_notices.push(record);
        } else if !is_live && previous_live {
            summary.offline_detected += 1;
            let live_since_ms = previous
                .as_ref()
                .map(|status| status.live_since_ms)
                .unwrap_or(0);
            offline_notices.push((record, live_since_ms));
        }
    }

    let Some(bot) = ctx.bot() else {
        tracing::debug!("当前宿主未提供 Bot 句柄，跳过直播推送");
        return Ok(summary);
    };

    for status in &live_notices {
        let subscriptions = store::subscriptions_for_uid(ctx.db(), &status.uid).await?;
        // 封面尺寸只需按 UP 主探测一次，供本轮所有订阅会话复用。
        let cover = if subscriptions
            .iter()
            .any(|subscription| api::supports_markdown(&subscription.route().platform))
        {
            api::cover_markdown(ctx.http(), &status.cover).await
        } else {
            None
        };
        for (index, subscription) in subscriptions.iter().enumerate() {
            if index > 0 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let cover = if api::supports_markdown(&subscription.route().platform) {
                cover.as_deref()
            } else {
                None
            };
            let outcome = send_live_card(
                ctx.db(),
                bot,
                &subscription.target(),
                &subscription.scope,
                status,
                cover,
                None,
            )
            .await?;
            if outcome == PushOutcome::Sent {
                summary.live_notified += 1;
            }
        }
    }

    if settings.notify_offline {
        for (status, live_since_ms) in &offline_notices {
            let subscriptions = store::subscriptions_for_uid(ctx.db(), &status.uid).await?;
            for (index, subscription) in subscriptions.iter().enumerate() {
                if index > 0 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                let markdown = api::supports_markdown(&subscription.route().platform);
                let target = subscription.target();
                let outcome = push_message(
                    ctx.db(),
                    Some(bot),
                    &target,
                    &subscription.scope,
                    &subscription.uid,
                    api::offline_message(&status.uname, &status.uid, *live_since_ms, now, markdown),
                )
                .await?;
                let outcome = if outcome == PushOutcome::Failed && markdown {
                    push_message(
                        ctx.db(),
                        Some(bot),
                        &target,
                        &subscription.scope,
                        &subscription.uid,
                        api::offline_message(
                            &status.uname,
                            &status.uid,
                            *live_since_ms,
                            now,
                            false,
                        ),
                    )
                    .await?
                } else {
                    outcome
                };
                if outcome == PushOutcome::Sent {
                    summary.offline_notified += 1;
                }
            }
        }
    }

    Ok(summary)
}

/// QQ 平台需要先读取封面尺寸写入 Markdown；其他平台不额外请求封面。
async fn live_cover(ctx: &PluginContext, platform: &str, status: &UpStatus) -> Option<String> {
    if api::supports_markdown(platform) {
        api::cover_markdown(ctx.http(), &status.cover).await
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushOutcome {
    Sent,
    Failed,
    Unreachable,
}

fn unreachable_reason(
    route: &RuntimeBotRoute,
    scope: &SubscriptionScope,
    error: &NuonoError,
) -> Option<&'static str> {
    if !api::supports_markdown(&route.platform) {
        return None;
    }

    let message = error.to_string();
    let has_code = |code: &str| message.contains(&format!("err_code={code}"));
    match scope {
        SubscriptionScope::Group(_) if has_code("40034101") || has_code("40054003") => {
            Some("机器人不在群内")
        }
        SubscriptionScope::Private(_) if has_code("40054004") => {
            Some("机器人非好友")
        }
        _ => None,
    }
}

async fn cleanup_unreachable_scope(
    db: &nuono_plugin::db::Database,
    route: &RuntimeBotRoute,
    scope: &SubscriptionScope,
    error: &NuonoError,
) -> NuonoResult<bool> {
    let Some(reason) = unreachable_reason(route, scope, error) else {
        return Ok(false);
    };

    let removed = store::delete_scope_subscriptions(db, route, scope).await?;
    let mut cleaned_uids = HashSet::new();
    for subscription in &removed {
        if cleaned_uids.insert(subscription.uid.as_str())
            && !store::has_any_subscription(db, &subscription.uid).await?
        {
            store::delete_status(db, &subscription.uid).await?;
        }
    }
    tracing::warn!(
        %reason,
        platform = %route.platform,
        session = %scope.id(),
        removed = removed.len(),
        %error,
        "推送目标不可达，已清理该会话的全部直播订阅"
    );
    Ok(true)
}

/// 发送开播卡片。
///
/// QQ 走原生 Markdown + 「输入并发送」键盘（通过 `call_routed` 下发带键盘的动作），
/// 其他平台或 QQ 失败时回退为纯文本 + 封面图；不可达会话会清理全部订阅且不回退。
async fn send_live_card(
    db: &nuono_plugin::db::Database,
    bot: &Bot,
    target: &RuntimeMessageTarget,
    scope: &SubscriptionScope,
    status: &UpStatus,
    cover: Option<&str>,
    reply_message_id: Option<&str>,
) -> NuonoResult<PushOutcome> {
    if api::supports_markdown(&target.route.platform) {
        match api::qq_live_action(target, status, cover, reply_message_id) {
            Ok(action) => {
                let sent = action.clone();
                match bot.call_routed(&target.route, action).await {
                    Ok(_) => return Ok(PushOutcome::Sent),
                    Err(error) => {
                        tracing::warn!(%error, action = %sent, "QQ 直播卡片发送失败");
                        if cleanup_unreachable_scope(db, &target.route, scope, &error).await? {
                            return Ok(PushOutcome::Unreachable);
                        }
                        tracing::warn!(action = %sent, "回退纯文本发送 QQ 直播提醒");
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "构造 QQ 直播卡片失败，回退纯文本"),
        }
    }
    push_message(
        db,
        Some(bot),
        target,
        scope,
        &status.uid,
        api::live_message(status),
    )
    .await
}

async fn push_message(
    db: &nuono_plugin::db::Database,
    bot: Option<&Bot>,
    target: &RuntimeMessageTarget,
    scope: &SubscriptionScope,
    uid: &str,
    message: MessageBuilder,
) -> NuonoResult<PushOutcome> {
    let Some(bot) = bot else {
        return Ok(PushOutcome::Failed);
    };
    match bot.send_routed(target, message).await {
        Ok(_) => Ok(PushOutcome::Sent),
        Err(error) => {
            tracing::warn!(
                %error,
                session = %scope.id(),
                uid,
                "直播提醒发送失败"
            );
            if cleanup_unreachable_scope(
                db,
                &target.route,
                scope,
                &error,
            )
            .await?
            {
                Ok(PushOutcome::Unreachable)
            } else {
                Ok(PushOutcome::Failed)
            }
        }
    }
}

fn baseline_status(info: &LiveInfo, now: i64) -> UpStatus {
    UpStatus {
        uid: info.uid.clone(),
        live_status: i64::from(info.is_live()),
        session_key: info.session_key(),
        uname: info.uname.clone(),
        title: info.title.clone(),
        room_id: info.room_id.clone(),
        cover: api::normalize_cover(&info.cover),
        area_parent: info.area_parent.clone(),
        area: info.area.clone(),
        live_since_ms: if info.is_live() {
            info.live_since_ms()
        } else {
            0
        },
        last_notify_ms: 0,
        updated_at_ms: now,
    }
}

fn display_name(uname: &str, uid: &str) -> String {
    if uname.trim().is_empty() {
        uid.to_owned()
    } else {
        uname.to_owned()
    }
}

fn fallback(current: &str, previous: Option<&String>) -> String {
    if !current.trim().is_empty() {
        current.to_owned()
    } else {
        previous.cloned().unwrap_or_default()
    }
}

struct LiveLifecycle {
    state: Arc<AppState>,
    watch: Option<ScheduledTask>,
}

impl LiveLifecycle {
    fn restart(&mut self, settings: &Config, boot_check: bool) -> NuonoResult<()> {
        if let Some(task) = self.watch.take() {
            task.cancel();
        }
        let interval = Duration::from_secs(settings.check_interval_seconds.clamp(60, 3600) as u64);
        let state = self.state.clone();
        let ctx = state.ctx.clone();
        let task = ctx.schedule("直播状态检查", Schedule::every(interval)?, move || {
            let state = state.clone();
            async move {
                match run_check(&state).await {
                    Ok(summary) if !summary.skipped => tracing::debug!(
                        checked = summary.checked,
                        live = summary.live_detected,
                        offline = summary.offline_detected,
                        notified = summary.live_notified + summary.offline_notified,
                        "直播状态检查完成"
                    ),
                    Ok(_) => {}
                    Err(error) => tracing::warn!(%error, "直播状态检查失败"),
                }
                Ok(())
            }
        })?;
        self.watch = Some(task);

        if boot_check && settings.boot_delay_seconds > 0 {
            let state = self.state.clone();
            let ctx = state.ctx.clone();
            let delay = Duration::from_secs(settings.boot_delay_seconds.min(600) as u64);
            ctx.spawn("首次直播状态检查", async move {
                tokio::time::sleep(delay).await;
                if let Err(error) = run_check(&state).await {
                    tracing::warn!(%error, "首次直播状态检查失败");
                }
            });
        }
        Ok(())
    }
}

#[async_trait]
impl MountedLifecycle for LiveLifecycle {
    async fn on_enable(&mut self) -> NuonoResult<()> {
        let settings = self.state.config.snapshot()?;
        self.restart(&settings, true)
    }

    async fn on_config_changed(&mut self, config: &Value) -> NuonoResult<()> {
        let settings = Config::from_value(config)?;
        self.restart(&settings, false)
    }

    async fn status_metrics(
        &self,
        _request: &PluginStatusRequest,
    ) -> NuonoResult<Vec<PluginStatusMetric>> {
        let db = self.state.ctx.db();
        let subscriptions = store::count_subscriptions(db).await.unwrap_or(0);
        let uids = store::count_uids(db).await.unwrap_or(0);
        Ok(vec![
            PluginStatusMetric::new("订阅主播", uids.to_string()),
            PluginStatusMetric::new("订阅关系", subscriptions.to_string()),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_qq_unreachable_group_and_private_targets() {
        let group = SubscriptionScope::Group("g".into());
        let private = SubscriptionScope::Private("u".into());
        let route = RuntimeBotRoute::new("qq_official", "instance", "bot");
        assert_eq!(
            unreachable_reason(
                &route,
                &group,
                &NuonoError::Platform(
            "QQ API POST /v2/groups/g/messages failed with 400 Bad Request (err_code=40034101): 机器人非群成员".into()
                ),
            ),
            Some("机器人不在群内")
        );
        assert_eq!(
            unreachable_reason(
                &route,
                &group,
                &NuonoError::Platform(
            "QQ API POST /v2/groups/g/messages failed with 400 Bad Request (err_code=40054003): 机器人不是群成员".into()
                ),
            ),
            Some("机器人不在群内")
        );
        assert_eq!(
            unreachable_reason(
                &route,
                &private,
                &NuonoError::Platform(
                    "QQ API POST /v2/users/u/messages failed with 400 Bad Request (err_code=40054004): not a friend".into()
                ),
            ),
            Some("私聊对象不是好友")
        );
        assert_eq!(
            unreachable_reason(
                &route,
                &private,
                &NuonoError::Platform(
                    "QQ API POST /v2/users/u/messages failed (err_code=40054013): user refused messages".into()
                ),
            ),
            None
        );
        assert_eq!(
            unreachable_reason(
                &route,
                &private,
                &NuonoError::Platform("不是好友".into()),
            ),
            None
        );
        assert_eq!(
            unreachable_reason(
                &route,
                &private,
                &NuonoError::Platform(
            "QQ API POST /v2/groups/g/messages failed with 400 Bad Request (err_code=40034105): 无主动消息权限".into()
                ),
            ),
            None
        );
        assert_eq!(
            unreachable_reason(
                &RuntimeBotRoute::new("onebot", "instance", "bot"),
                &group,
                &NuonoError::Platform("机器人非群成员".into()),
            ),
            None
        );
    }
}
