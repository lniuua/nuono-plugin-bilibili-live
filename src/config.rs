use nuono_plugin::{ConfigSchema, PermissionLevel};

/// 默认值、表单与校验都从这份声明生成；运行期以数据库保存的显式配置差异优先。
#[derive(Debug, ConfigSchema)]
pub struct Config {
    /// 自动检查间隔，低于 60 秒按 60 秒执行
    #[config(default = 180, min = 60, max = 3600, unit = "秒", section = "推送", order = 1)]
    pub check_interval_seconds: i64,

    /// 插件启用后延迟多久执行首次检查，避免与宿主启动争抢
    #[config(default = 20, min = 0, max = 600, unit = "秒", section = "推送", order = 2)]
    pub boot_delay_seconds: i64,

    /// 是否推送下播提醒
    #[config(
        default = true,
        label = "下播提醒",
        section = "推送",
        widget = "switch",
        order = 3
    )]
    pub notify_offline: bool,

    /// 单次向 B 站接口查询的 UID 数量，接口上限为 50
    #[config(default = 50, min = 1, max = 50, section = "推送", order = 4)]
    pub batch_size: i64,

    /// 订阅和取消订阅所需的最低权限，站长/站点管理员始终放行
    #[config(
        default = "group_admin",
        label = "订阅权限",
        description = "谁可以订阅或取消订阅直播提醒",
        section = "权限",
        widget = "select",
        options = [
            ("所有人", "everyone"),
            ("群管理员", "group_admin"),
            ("群主", "group_owner")
        ],
        order = 1
    )]
    pub manage_permission: String,
}

impl Config {
    /// 把配置文本解析为权限等级；未知值按群管理员处理，避免误开放给全员。
    pub fn manage_level(&self) -> PermissionLevel {
        PermissionLevel::parse(&self.manage_permission).unwrap_or(PermissionLevel::GroupAdmin)
    }
}
