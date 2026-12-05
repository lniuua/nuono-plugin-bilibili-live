//! B 站直播状态查询、时间格式化与推送文案构造。

use std::collections::HashMap;
use std::time::Duration;

use nuono_plugin::prelude::*;
use nuono_plugin::serde_json::{self, Value};
use nuono_plugin::{PluginHttpClient, RuntimeMessageTarget, SendableMessage};

use crate::store::UpStatus;

const API_URL: &str = "https://api.live.bilibili.com/room/v1/Room/get_status_info_by_uids";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/120.0 Safari/537.36";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const BEIJING_OFFSET_MS: i64 = 8 * 60 * 60 * 1000;
const MAX_BATCH_SIZE: usize = 50;
/// 封面尺寸探测的读取上限与最宽像素，避免异常大图占用内存或撑爆推送。
const MAX_COVER_BYTES: usize = 5 * 1024 * 1024;
const MAX_COVER_WIDTH: u32 = 1080;

/// 单个 UP 主的直播状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveInfo {
    pub uid: String,
    pub uname: String,
    pub title: String,
    pub room_id: String,
    pub live_status: i64,
    pub live_time: String,
    pub cover: String,
    pub area_parent: String,
    pub area: String,
}

impl LiveInfo {
    pub fn is_live(&self) -> bool {
        self.live_status == 1
    }

    /// 同一场直播的稳定标识；live_time 变化即视为重新开播。
    pub fn session_key(&self) -> String {
        if self.is_live() {
            format!("{}_{}", self.room_id, self.live_time)
        } else {
            String::new()
        }
    }

    pub fn live_since_ms(&self) -> i64 {
        parse_bilibili_time_ms(&self.live_time).unwrap_or(0)
    }

    pub fn from_json(uid: &str, item: &Value) -> Self {
        Self {
            uid: string_field(item, "uid").filter(|value| !value.is_empty()).unwrap_or_else(|| uid.to_owned()),
            uname: string_field(item, "uname").unwrap_or_default(),
            title: string_field(item, "title").unwrap_or_default(),
            room_id: string_field(item, "room_id").unwrap_or_default(),
            live_status: item.get("live_status").and_then(Value::as_i64).unwrap_or(0),
            live_time: string_field(item, "live_time").unwrap_or_default(),
            cover: string_field(item, "cover_from_user")
                .filter(|value| !value.is_empty())
                .or_else(|| string_field(item, "keyframe"))
                .unwrap_or_default(),
            area_parent: string_field(item, "area_v2_parent_name")
                .or_else(|| string_field(item, "area_parent_name"))
                .unwrap_or_default(),
            area: string_field(item, "area_v2_name")
                .or_else(|| string_field(item, "area_name"))
                .unwrap_or_default(),
        }
    }
}

/// 通过宿主共享 HTTP 客户端访问 B 站批量接口。
#[derive(Clone, Debug)]
pub struct HttpLiveStatusSource {
    http: PluginHttpClient,
}

impl HttpLiveStatusSource {
    pub fn new(http: PluginHttpClient) -> Self {
        Self { http }
    }

    /// 批量查询直播状态；接口单次最多 50 个 UID。
    pub async fn fetch(
        &self,
        uids: &[String],
        batch_size: usize,
    ) -> NuonoResult<HashMap<String, LiveInfo>> {
        let mut unique: Vec<String> = uids
            .iter()
            .map(|uid| uid.trim().to_owned())
            .filter(|uid| !uid.is_empty())
            .collect();
        unique.sort();
        unique.dedup();
        if unique.is_empty() {
            return Ok(HashMap::new());
        }

        let batch_size = batch_size.clamp(1, MAX_BATCH_SIZE);
        let mut statuses = HashMap::new();
        for chunk in unique.chunks(batch_size) {
            let ids: Vec<i64> = chunk
                .iter()
                .filter_map(|uid| uid.parse::<i64>().ok())
                .collect();
            if ids.is_empty() {
                continue;
            }
            let response = self
                .http
                .raw()
                .post(API_URL)
                .header("User-Agent", USER_AGENT)
                .header("Referer", "https://live.bilibili.com/")
                .header("Origin", "https://live.bilibili.com")
                .timeout(REQUEST_TIMEOUT)
                .json(&serde_json::json!({ "uids": ids }))
                .send()
                .await
                .map_err(|error| NuonoError::Http(error.to_string()))?;
            let http_status = response.status();
            if !http_status.is_success() {
                return Err(NuonoError::Http(format!("B 站直播接口返回 HTTP {http_status}")));
            }
            let body: Value = response
                .json()
                .await
                .map_err(|error| NuonoError::Http(error.to_string()))?;
            let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if code != 0 {
                let message = string_field(&body, "message")
                    .or_else(|| string_field(&body, "msg"))
                    .unwrap_or_default();
                return Err(NuonoError::Http(format!(
                    "B 站直播接口返回 code={code} {message}"
                )));
            }
            let Some(data) = body.get("data").and_then(Value::as_object) else {
                continue;
            };
            for (key, item) in data {
                let info = LiveInfo::from_json(key, item);
                statuses.insert(info.uid.clone(), info);
            }
        }
        Ok(statuses)
    }
}

/// 解析 `订阅up123`、`订阅 UP 123`、`订阅直播 123` 中的 UID。
pub fn parse_uid(raw: &str) -> Option<String> {
    let mut rest = raw.trim();
    if rest.get(..2).is_some_and(|head| head.eq_ignore_ascii_case("up")) {
        rest = &rest[2..];
    } else if let Some(stripped) = rest.strip_prefix("直播") {
        rest = stripped;
    }
    let rest = rest.trim_start_matches(['@', '#', ':', '：', ' ']).trim();
    if rest.is_empty()
        || rest.len() > 20
        || !rest.chars().all(|ch| ch.is_ascii_digit())
    {
        return None;
    }
    Some(rest.to_owned())
}

/// 统一封面地址协议，避免部分平台拒绝 `//` 或明文 HTTP。
pub fn normalize_cover(url: &str) -> String {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        url.to_owned()
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// 把 B 站返回的北京时间字符串解析为毫秒时间戳；无法解析时返回 `None`。
pub fn parse_bilibili_time_ms(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.is_empty() || value.starts_with("0000") {
        return None;
    }
    if value.chars().all(|ch| ch.is_ascii_digit()) {
        let number = value.parse::<i64>().ok()?;
        return Some(if number > 1_000_000_000_000 {
            number
        } else {
            number.saturating_mul(1000)
        });
    }

    let mut parts = value.split_whitespace();
    let date = parts.next()?;
    let time = parts.next()?;
    let mut date_parts = date.split('-');
    let year = date_parts.next()?.parse::<i64>().ok()?;
    let month = date_parts.next()?.parse::<i64>().ok()?;
    let day = date_parts.next()?.parse::<i64>().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut time_parts = time.split(':');
    let hour = time_parts.next()?.parse::<i64>().ok()?;
    let minute = time_parts.next()?.parse::<i64>().ok()?;
    let second = time_parts
        .next()
        .and_then(|part| part.get(..2))
        .and_then(|part| part.parse::<i64>().ok())
        .unwrap_or(0);
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..60).contains(&second) {
        return None;
    }

    let seconds = days_from_civil(year, month, day)
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(BEIJING_OFFSET_MS / 1000)?;
    seconds.checked_mul(1000)
}

/// 按北京时间格式化毫秒时间戳。
pub fn format_datetime_ms(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    let local = ms + BEIJING_OFFSET_MS;
    let days = local.div_euclid(86_400_000);
    let remainder = local.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let hour = remainder / 3_600_000;
    let minute = (remainder % 3_600_000) / 60_000;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

pub fn format_duration(ms: i64) -> String {
    if ms <= 0 {
        return "未知".to_owned();
    }
    let total_minutes = ((ms + 30_000) / 60_000).max(1);
    let hours = total_minutes / 60;
    let minutes = total_minutes % 60;
    match (hours, minutes) {
        (0, minutes) => format!("{minutes} 分钟"),
        (hours, 0) => format!("{hours} 小时"),
        (hours, minutes) => format!("{hours} 小时 {minutes} 分钟"),
    }
}

/// 平台是否支持原生 Markdown 富消息；不支持时由插件直接发送纯文本，避免聊天端出现原始符号。
pub fn supports_markdown(platform: &str) -> bool {
    matches!(platform, "qq" | "qq_official")
}

/// 事件所在平台是否支持原生 Markdown（优先读取消息路由）。
pub fn event_supports_markdown(event: &Value) -> bool {
    let platform = event
        .get("route")
        .and_then(|route| route.get("platform"))
        .and_then(Value::as_str)
        .or_else(|| event.get("platform").and_then(Value::as_str))
        .unwrap_or_default();
    supports_markdown(platform)
}

/// 渲染结构化通知：Markdown 平台加粗标题与字段名，其他平台保持纯文本。
pub fn notice(markdown: bool, title: &str, fields: &[(&str, &str)], footer: Option<&str>) -> String {
    let mut lines = Vec::with_capacity(fields.len() + usize::from(footer.is_some()) + 1);
    lines.push(if markdown {
        format!("**{title}**")
    } else {
        title.to_owned()
    });
    for (label, value) in fields {
        lines.push(if markdown {
            format!("**{label}：** {value}")
        } else {
            format!("{label}：{value}")
        });
    }
    if let Some(footer) = footer {
        lines.push(footer.to_owned());
    }
    lines.join("\n")
}

/// 读取封面尺寸并生成 QQ Markdown 内嵌图片行。
///
/// QQ 手机端的 Markdown 图片必须带 `#宽px #高px`，否则会退化成「[图片]」占位文字，
/// 桌面端则没有这个限制。读取失败时返回 `None`，由调用方退回图片消息段。
pub async fn cover_markdown(http: &PluginHttpClient, cover: &str) -> Option<String> {
    let url = normalize_cover(cover);
    if url.is_empty() {
        return None;
    }
    let bytes = http.get_bytes(&url).await.ok()?;
    let (width, height) = image_dimensions(&bytes)?;
    Some(cover_line(&url, width, height))
}

/// 只读取图片头部，不完整解码像素。
fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.is_empty() || bytes.len() > MAX_COVER_BYTES {
        return None;
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (width, height) = reader.into_dimensions().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// 生成带尺寸的 Markdown 图片行；宽度超过 1080 时等比缩小，避免推送图过大。
fn cover_line(url: &str, width: u32, height: u32) -> String {
    let (width, height) = if width > MAX_COVER_WIDTH {
        let scaled = (u64::from(height) * u64::from(MAX_COVER_WIDTH) / u64::from(width)).max(1);
        (
            MAX_COVER_WIDTH,
            u32::try_from(scaled).unwrap_or(MAX_COVER_WIDTH),
        )
    } else {
        (width, height)
    };
    format!("![直播封面 #{width}px #{height}px]({url})")
}

/// 直播间地址。
pub fn room_url(status: &UpStatus) -> String {
    format!("https://live.bilibili.com/{}", status.room_id)
}

fn live_fields(status: &UpStatus) -> Vec<(&'static str, String)> {
    let mut fields = vec![
        ("主播", display_name(&status.uname, &status.uid)),
        ("标题", default_text(&status.title, "无标题")),
    ];
    let area = [status.area_parent.as_str(), status.area.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if !area.is_empty() {
        fields.push(("分区", area));
    }
    let live_since = format_datetime_ms(status.live_since_ms);
    if !live_since.is_empty() {
        fields.push(("开播时间", live_since));
    }
    fields
}

/// QQ 原生 Markdown 卡片的消息段：抬头、内嵌封面与字段。
pub fn live_segments(status: &UpStatus, cover_line: Option<&str>) -> Vec<MessageSegment> {
    let mut segments = Vec::with_capacity(3);
    match cover_line {
        // 封面写进 Markdown 正文并带尺寸，手机端才会渲染成图片。
        Some(line) => segments.push(MessageSegment::markdown(format!("**🔴 开播提醒**\n{line}"))),
        None => {
            segments.push(MessageSegment::markdown("**🔴 开播提醒**"));
            let cover = normalize_cover(&status.cover);
            if !cover.is_empty() {
                segments.push(MessageSegment::image(cover));
            }
        }
    }
    let body: Vec<String> = live_fields(status)
        .into_iter()
        .map(|(label, value)| format!("**{label}：** {value}"))
        .collect();
    // 正文另起一行，避免与前置的封面图片拼在同一行。
    segments.push(MessageSegment::markdown(format!("\n{}", body.join("\n"))));
    segments
}

/// 纯文本提醒（非 QQ 平台，以及 QQ 发送失败时的兜底）。
pub fn live_message(status: &UpStatus) -> MessageBuilder {
    let mut lines = vec!["🔴 开播提醒".to_owned()];
    lines.extend(
        live_fields(status)
            .into_iter()
            .map(|(label, value)| format!("{label}：{value}")),
    );
    // 非 QQ 平台没有跳转按钮，正文保留直播间链接。
    lines.push(format!("直播间：{}", room_url(status)));
    with_cover(MessageBuilder::new().text(lines.join("\n")), &status.cover)
}

/// QQ 原生键盘：「取消订阅」是输入并发送按钮（action.type = 2），
/// 点击后由客户端把指令直接发到当前会话，不经过宿主交互令牌。
pub fn live_keyboard(uid: &str, room_url: &str) -> Value {
    serde_json::json!({
        "content": {
            // QQ 的 rows 每一项必须是 { "buttons": [...] }，直接放数组会被判为请求数据异常。
            "rows": [{
                "buttons": [
                    {
                        "id": "b0-0",
                        "render_data": {
                            "label": "跳转直播间",
                            "visited_label": "跳转直播间",
                            "style": 1
                        },
                        "action": {
                            "type": 0,
                            "data": room_url,
                            "permission": {
                                "type": 2,
                                "specify_user_ids": [],
                                "specify_role_ids": []
                            },
                            "unsupport_tips": ""
                        }
                    },
                    {
                        "id": "b0-1",
                        "render_data": {
                            "label": "取消订阅",
                            "visited_label": "已取消",
                            "style": 0
                        },
                        "action": {
                            "type": 2,
                            "data": format!("取消订阅up{uid}"),
                            "enter": true,
                            "reply": false,
                            "permission": {
                                "type": 2,
                                "specify_user_ids": [],
                                "specify_role_ids": []
                            },
                            "unsupport_tips": "请升级 QQ 后使用"
                        }
                    }
                ]
            }]
        }
    })
}

/// 组装 QQ 原生 `send_msg` 动作：Markdown 卡片 + 输入并发送键盘。
///
/// `reply_message_id` 是触发消息的 `message_id`（不是 `event_id`）。QQ 只允许用消息 ID
/// 做被动回复；网关事件 ID（`GROUP_MESSAGE_CREATE:...`）会返回 40034027。
pub fn qq_live_action(
    target: &RuntimeMessageTarget,
    status: &UpStatus,
    cover_line: Option<&str>,
    reply_message_id: Option<&str>,
) -> NuonoResult<Value> {
    let message = SendableMessage::Segments(live_segments(status, cover_line));
    let mut action = nuono_plugin::api::routed::build_send_msg_action_owned(
        &target.route.platform,
        target,
        message,
    )?;
    if let Some(params) = action.get_mut("params").and_then(Value::as_object_mut) {
        params.insert(
            "keyboard".into(),
            live_keyboard(&status.uid, &room_url(status)),
        );
        if let Some(message_id) = reply_message_id {
            params.insert("message_id".into(), Value::String(message_id.to_owned()));
        }
    }
    Ok(action)
}

pub fn offline_message(
    uname: &str,
    uid: &str,
    live_since_ms: i64,
    now_ms: i64,
    markdown: bool,
) -> MessageBuilder {
    let name = display_name(uname, uid);
    let duration = format_duration(now_ms - live_since_ms);
    if markdown {
        MessageBuilder::new().markdown(format!(
            "**🌙 主播下播啦～**\n**主播：** {name}\n本次直播时长：{duration}"
        ))
    } else {
        MessageBuilder::new().text(
            [
                "🌙 主播下播啦～".to_owned(),
                format!("主播：{name}"),
                format!("本次直播时长：{duration}"),
            ]
            .join("\n"),
        )
    }
}

fn with_cover(builder: MessageBuilder, cover: &str) -> MessageBuilder {
    let cover = normalize_cover(cover);
    if cover.is_empty() {
        builder
    } else {
        builder.image(cover)
    }
}

fn display_name(uname: &str, uid: &str) -> String {
    default_text(uname, uid)
}

fn default_text(value: &str, fallback: &str) -> String {
    if value.trim().is_empty() {
        fallback.to_owned()
    } else {
        value.to_owned()
    }
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Howard Hinnant 的 days-from-civil 算法，避免额外引入时间库。
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (if month <= 2 { year + 1 } else { year }, month, day)
}
