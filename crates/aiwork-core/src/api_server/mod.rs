pub mod api_keys;
pub mod api_logger;
pub mod auth;
pub mod codearts_route;
pub mod config_cache;
pub mod context_window;
pub mod custom_lb;
pub mod custom_models;
pub mod custom_route;
pub mod cross_pool;
pub mod dispatch;
pub mod efforts;
pub mod gateway_settings;
pub mod models_sync;
pub mod org_index;
pub mod pool;
pub mod payload;
pub mod qoder_route;
pub mod retry;
pub mod routes;
pub mod runtime;
pub mod server;
pub mod sse;
pub mod status_page;
pub mod trae_agent;
pub mod trae_images;
pub mod trae_reconcile;
pub mod unified_catalog;
pub mod usage;
pub mod wb_catalog;
pub mod wb_images;
pub mod wb_model_route;
pub mod wb_payload;
pub mod wb_responses;
pub mod wb_route;
pub mod wb_sse;
pub mod wb_sticky;
pub mod wb_toolexec;
pub mod wb_upstream;

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

pub use api_logger::{ApiLogRecentResult, ApiLogger};
pub use pool::ApiPool;

/// SOLO 上游常量
/// cloud_agent（create_agent_task）端点与版本常量见 trae_agent 模块（issue #277）：
/// 旧 llm_utils_chat 端点已随上游通道升级废弃（4011/429 端点级限制）
pub const AGENT_HOST: &str = "https://trae-api-cn.mchost.guru";
pub const APP_ID: &str = "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8";
pub const IDE_VERSION: &str = "0.1.50";
pub const IDE_VERSION_CODE: &str = "20260811";
pub const FUNCTION: &str = "solo_work_lite";
pub const DEFAULT_MODEL: &str = "deepseek-v4-flash";
pub const REFERER_BASE: &str = "https://trae-api-cn.mchost.guru";

/// API 服务器运行时共享状态（传入 axum State）
pub struct ApiSharedState {
    /// SOLO 上游账号池（trae llm_utils_chat）
    pub pool: ApiPool,
    /// WorkBuddy 上游账号池（copilot /v2/chat/completions，T2.1）；
    /// 与 SOLO 池并存，按模型目录路由（wb_catalog 命中 → WB 池）
    pub wb_pool: ApiPool,
    /// WB 上游开关（api_pool.json.wb_enabled；关闭时 WB 模型返回 400）
    pub wb_enabled: std::sync::atomic::AtomicBool,
    /// WB 指纹清洗开关（F-30，默认开；wb_template_map 清洗联动）
    pub wb_sanitize: std::sync::atomic::AtomicBool,
    /// 默认深度思考（T5.3/F-62）：客户端未显式请求 reasoning_effort 时默认 high
    pub wb_default_thinking: std::sync::atomic::AtomicBool,
    /// 工具代执行（T5.5/F-64）：客户端声明 web_search 类工具时代理侧代执行
    pub wb_tool_exec: std::sync::atomic::AtomicBool,
    /// 后台任务降级（T5.6③/F-65）：标题/摘要类短请求路由到目录最低倍率模型
    pub wb_bg_downgrade: std::sync::atomic::AtomicBool,
    /// 长上下文降档（F-76④）：输入粗估 ≥100k token 的请求自动换 flash 档模型
    pub wb_longctx_downgrade: std::sync::atomic::AtomicBool,
    /// 慢请求竞速对冲阈值毫秒（F-76③，0 = 关闭；默认 8000，运行时 clamp 1s–8s）：
    /// 流式首字节超过该阈值且池内有其他健康账号时向第二账号发对冲请求
    pub wb_hedge_threshold_ms: std::sync::atomic::AtomicU64,
    /// Trae 池慢请求竞速对冲阈值毫秒（0 = 关闭；默认 8000，运行时 clamp 1s–8s），
    /// 与 Buddy/Qoder 池互不共享
    pub trae_hedge_threshold_ms: std::sync::atomic::AtomicU64,
    /// 池粘性 TTL 秒（F-76② per-pool，默认 300）：TTL 内同会话必落同一池同账号，
    /// 上游 KV cache 复用直接砍 prefill 时间。三池各自配置，record_sticky 按
    /// 胜出池取对应值（旧版单字段三池共用已拆分）
    pub trae_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64,
    /// Buddy 池粘性 TTL 秒（per-pool，默认 300）
    pub wb_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64,
    /// Qoder 池粘性 TTL 秒（per-pool，默认 300）
    pub qoder_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64,
    /// buddy-ai（国际版）池粘性 TTL 秒（per-pool，默认 300；§4.2 粘性按池独立）
    pub buddy_ai_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64,
    /// buddy-ai 竞速对冲阈值毫秒（per-pool 独立配置，0 = 关闭；WbView::route_hedge_ms
    /// 按 CN/Intl 档取值）
    pub buddy_ai_hedge_threshold_ms: std::sync::atomic::AtomicU64,
    /// buddy-ai 显式会话粘性开关（§4.2：qoder_sticky_enabled 同款独立开关，
    /// 默认关——国际档显式开启制；wb 档粘性恒开不受此字段影响）
    pub buddy_ai_sticky_enabled: std::sync::atomic::AtomicBool,
    /// WB 池伪流式开关（issue #213，默认关）：客户端 stream:true 时内部走聚合管线，
    /// 成功后合成 SSE 下发——断流场景全部可无损换号重试
    pub wb_pseudo_stream: std::sync::atomic::AtomicBool,
    /// buddy-ai 档伪流式开关（独立配置，与 CN 档分开灰度）
    pub buddy_ai_pseudo_stream: std::sync::atomic::AtomicBool,
    /// Trae 池伪流式开关（issue #241，默认关）：客户端 stream:true 时内部走
    /// Trae 聚合管线，成功后合成 SSE 下发——流内 4054/断流/空完成全部可
    /// 无损换号重试（原流式路径流中报错只能透传给客户端）
    pub trae_pseudo_stream: std::sync::atomic::AtomicBool,
    /// WB 换号重试预算（issue #213 阶段2，0 = 旧行为：重试机会 = 池内账号数）
    pub wb_retry_budget: std::sync::atomic::AtomicU32,
    /// buddy-ai 档换号重试预算（同构独立配置）
    pub buddy_ai_retry_budget: std::sync::atomic::AtomicU32,
    /// 伪流式等待期 keep-alive 间隔秒（issue #213，0 = 关闭）：聚合期间周期性
    /// 向客户端下发 SSE 注释帧防中间层空闲超时断连
    pub pseudo_keepalive_secs: std::sync::atomic::AtomicU64,
    /// 伪流式首字降级阈值秒（issue #213 P3-3，默认 10 对齐 F-34，0 = 关闭）：
    /// 流式路径首字等待超时时改投聚合内核（慢首字 ≠ 账号故障，不冷却）
    pub pseudo_ttft_fallback_secs: std::sync::atomic::AtomicU64,
    /// 免费活动模型倍率覆盖（issue #111/#156，默认开）：开启时 Qwen3.8-Flash /
    /// DeepSeek-Flash 目录倍率按 0 处理——展示 0× + 取号豁免零积分过滤；上游
    /// 活动结束后关闭恢复官方同步倍率（api_pool.json.qoder_flash_free_rate 持久化）
    pub qoder_flash_free_rate: std::sync::atomic::AtomicBool,
    /// Trae 池参与调度开关（api_pool.json.trae_enabled，默认开）：关闭后 Trae 目录
    /// 模型不路由 Trae 池（每个资源池管理自己的开关，与 wb_enabled/qoder_enabled 同族）
    pub trae_enabled: std::sync::atomic::AtomicBool,
    // ── Qoder 上游（p3-3 移植，gateway.qoder.com.cn 推理网关）─────────────
    /// Qoder 上游账号池：独立池实例与 SOLO/WB 并列；Qoder 无积分余额概念，
    /// 调度只看冷却/禁用/在途。凭证正文不在池内（access_token 会过期），
    /// 请求时经 qoder_identity 回调解析
    pub qoder_pool: ApiPool,
    /// Qoder 上游开关（api_pool.json.qoder_enabled；关闭时 Qoder 模型不参与路由）
    pub qoder_enabled: std::sync::atomic::AtomicBool,
    /// Qoder 凭证解析回调（网关层无 AppState 引用，由启动方注入）：
    /// 入参账号 uid（token store 键），返回经 secure 回填与 effective 合并的
    /// 完整凭证（PAT 换 24h 作业令牌 / 刷新链路在闭包内走全防护）。
    /// None（单测/未启用 Qoder）时 Qoder 池不参与路由
    pub qoder_identity:
        Option<std::sync::Arc<dyn Fn(&str) -> Result<crate::tasks::qoder_common::QoderCreds, String> + Send + Sync>>,
    /// Qoder 慢请求竞速对冲阈值毫秒（F-80-余 v2 移植，0 = 关闭；默认 8000，
    /// 运行时 clamp 1s–8s 同 WB）：流式/聚合首字节超阈值且池内有其他健康账号时
    /// 向第二账号发对冲请求，先出首字者胜
    pub qoder_hedge_threshold_ms: std::sync::atomic::AtomicU64,
    /// Qoder 会话粘性开关（F-80-余 v2 移植，默认关）：开启后同会话（conversationId /
    /// 消息指纹）TTL 内绑定同一 Qoder 账号；同账号 + 同种子派生同一上游 session_id
    pub qoder_sticky_enabled: std::sync::atomic::AtomicBool,
    /// Qoder 会话粘性存储（F-80-余 v2 移植）：与 wb_sticky 共用 sticky_bindings 表，
    /// 键命名空间 "q:" 隔离，互不串绑
    pub qoder_sticky: wb_sticky::StickyStore,
    /// Qoder 池指纹清洗开关（issue #158，默认开）：请求侧 sanitize + 模板映射 +
    /// 工具别名正向改写、响应侧逆映射回改；与 Trae 池 wb_sanitize 独立（池级
    /// 风控画像不同，分开治理），UI「指纹清洗」tab 池级开关热切换
    pub qoder_sanitize: std::sync::atomic::AtomicBool,
    // ── CodeArts 上游（华为云码道，snap-access 推理网关；AK/SK 签名）─────────
    /// CodeArts 上游账号池：独立池实例与 SOLO/WB/Qoder 并列；池内仅存账号快照
    /// （jwt 槽位留空），AK/SK 真凭证由 codearts_identity 回调按需解析
    pub codearts_pool: ApiPool,
    /// CodeArts 上游开关（api_pool.json.codearts_enabled；默认关，资源调度页显式开启）
    pub codearts_enabled: std::sync::atomic::AtomicBool,
    /// CodeArts 凭证解析回调：入参账号 id，返回 AK/SK（vault 解密，内存签名，零明文日志）
    pub codearts_identity:
        Option<std::sync::Arc<dyn Fn(&str) -> Result<crate::tasks::codearts_common::CodeartsCreds, String> + Send + Sync>>,
    /// CodeArts 慢请求竞速对冲阈值毫秒（0 = 关闭；run_codearts_stream 首字对冲已接线）
    pub codearts_hedge_threshold_ms: std::sync::atomic::AtomicU64,
    /// CodeArts 会话粘性开关（默认开，serde default=true，保上游 prompt cache）
    pub codearts_sticky_enabled: std::sync::atomic::AtomicBool,
    /// CodeArts 会话粘性存储（"c:" 命名空间，与 wb/qoder 互不串绑）
    pub codearts_sticky: wb_sticky::StickyStore,
    /// CodeArts 池粘性 TTL 秒（默认 300，per-pool）
    pub codearts_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64,
    /// CodeArts 指纹清洗开关（预留，精简版不消费）
    pub codearts_sanitize: std::sync::atomic::AtomicBool,
    // ── Buddy 国际版（buddy-ai）独立池（§3.4 隔离清单）─────────────────────
    /// buddy-ai 上游账号池：与 wb 池并列的独立池实例（§3.1 硬约束 1：禁止混居）
    pub buddy_ai_pool: ApiPool,
    /// buddy-ai 上游开关（api_pool.json.buddy_ai_enabled；默认关——dispatch
    /// 「buddy-ai」档显式开启制，由用户在 API 服务页显式开启国际档）
    pub buddy_ai_enabled: std::sync::atomic::AtomicBool,
    /// Trae 池会话粘性存储（per-pool 会话粘性批次新增）：与 wb/qoder sticky 共用
    /// sticky_bindings 表，键命名空间 "t:" 隔离；会话→账号绑定供 Trae 取号粘住
    ///（显式 conversationId / 消息指纹双模式，TTL 经 trae_sticky_ttl_secs 配置）
    pub trae_sticky: wb_sticky::StickyStore,
    /// 会话粘性双模式存储（T2.4/F-31，仅 WB 上游消费）
    pub wb_sticky: wb_sticky::StickyStore,
    /// buddy-ai 显式会话粘性存储（§4.2：`g:` 前缀命名空间，与 wb/qoder/trae 互不串绑）
    pub buddy_ai_sticky: wb_sticky::StickyStore,
    /// 会话池粘性（统一网关 §4.4，内存态不落盘、重启即清）：
    /// session_key → (上次成功服务的资源池, 过期时间 Unix 秒)，TTL 60s 软粘
    pub pool_sticky: Mutex<std::collections::HashMap<String, (dispatch::TargetPool, i64)>>,
    /// custom 上游组会话粘上游（P2）：session_key → (cm.id, 过期 Instant)，
    /// TTL 60s，内存态不落盘（与池粘性同口径；custom_lb 模块消费）
    pub custom_upstream_sticky:
        Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
    /// custom 上游组加权轮询计数（P2）：canonical 模型名 → 组内共享计数器——
    /// 按模型分组各计各的，避免单全局计数器跨组交替破坏组内分布
    pub custom_lb_counters: Mutex<std::collections::HashMap<String, std::sync::atomic::AtomicUsize>>,
    /// 模型级冷却（F-34）：model → (until 秒, 连续失败次数)；10→20→40s 渐进退避，
    /// 优先级高于 Key 级冷却
    pub model_cooldowns: Mutex<std::collections::HashMap<String, (i64, u32)>>,
    /// buddy-ai（国际版）模型级冷却独立实例（§4.2：Intl 池冷却表独立——同名模型
    /// 跨区不混轮，CN 侧模型故障不得冷却 Intl 池同型号，反之亦然）
    pub buddy_ai_model_cooldowns: Mutex<std::collections::HashMap<String, (i64, u32)>>,
    /// 账号×模型维度冷却（issue #206）：(uid, model) → 冷却截止 Unix 秒。
    /// 上游 429（SoftRate）实为模型维度限流——只记该账号对该模型的冷却，
    /// 不再钉账号级 until，避免一个模型被限 → 全池进冷却 → 其他模型 503。
    /// 严禁把 SoftRate 写入整池 model_cooldowns（会回归 issue #159）
    pub wb_account_model_cooldowns: Mutex<std::collections::HashMap<(String, String), i64>>,
    /// buddy-ai 档账号×模型冷却独立实例（§4.2 同名模型跨区不混轮）
    pub buddy_ai_account_model_cooldowns: Mutex<std::collections::HashMap<(String, String), i64>>,
    pub default_model: String,
    /// 数据目录（读取/持久化 api_models.json 的 function 自学习覆盖）
    pub data_dir: std::path::PathBuf,
    pub total_requests: AtomicU64,
    /// 当前并发数（统一网关 §4.5）：由 InflightGuard RAII 维护，覆盖全部业务端点。
    /// Arc 包装使 guard 可跨 spawn_blocking/流任务持有（'static + Send）
    pub inflight: Arc<AtomicU64>,
    pub active_uid: Mutex<Option<String>>,
    pub last_error: Mutex<Option<String>>,
    pub logger: ApiLogger,
    /// Debug 模式：开启后记录完整请求/响应到 API 日志
    pub debug_enabled: std::sync::atomic::AtomicBool,
    /// 用量统计（内存累积；落盘由持久化 flusher 削峰，网关性能批次 C）
    pub usage: Mutex<usage::UsageFile>,
    /// 用量待落盘脏队列（批次 C）：记账只记内存 + 标记 (桶, 日)，
    /// 后台 flusher（2s）与 stop 时统一落盘，消除每请求一次 SQLite 写事务
    pub usage_dirty: Mutex<Vec<(usage::UsageBucket, String)>>,
    /// WB 上游健康探针（F-34 ④/§2.2 频控）：最近探测 Unix 毫秒；-1 = 尚未探测
    pub wb_probe_ts_ms: std::sync::atomic::AtomicI64,
    /// WB 上游健康探针结果：-1 未探测 / 0 不可达 / 1 在线
    pub wb_probe_ok: std::sync::atomic::AtomicI64,
    /// buddy-ai（国际版）上游健康探针（G8 审查修复）：与 wb_probe 同频控口径，
    /// 探测 BILLING_BASE_GLOBAL（workbuddy.ai）；-1 未探测 / 0 不可达 / 1 在线
    pub buddy_ai_probe_ts_ms: std::sync::atomic::AtomicI64,
    /// buddy-ai（国际版）上游健康探针结果：-1 未探测 / 0 不可达 / 1 在线
    pub buddy_ai_probe_ok: std::sync::atomic::AtomicI64,
    /// Trae 上游 401 自愈回调（issue #27 方案 B；网关层无 AppState 引用，由启动方注入）：
    /// 入参 user_id，内部走 refresh_jwt_impl 全防护链路强制刷新并持久化。
    /// None（单测/降级构造）时 401 维持原「note_error + 换号」语义
    pub trae_jwt_refresh: Option<std::sync::Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>>,
    /// 跨池回退日志节流表（model|reason → 最近落盘 Unix 秒）：
    /// 上游 504 期间回退逐请求发生，未节流会让 app.log 被同一行刷爆并产生
    /// 每请求一次同步文件 IO（审查修复）
    pub fallback_log_at: Mutex<std::collections::HashMap<String, i64>>,
    /// WB 网关 401 升级置位回调（issue #298 P2）：同账号连续 401 且同池交叉判定
    /// 命中时调用——内部走 wb_common::mark_needs_relogin（落库 + 告警），
    /// 让看板徽标与网关取号剔除即时生效。None（单测/未注入）时只计数不置位
    pub wb_mark_needs_relogin: Option<std::sync::Arc<dyn Fn(&str, &str) + Send + Sync>>,
}

/// 测试专用：全字段默认构造（custom_route 端到端轮换测试等无 fixture 的
/// 测试模块复用；开关取生产默认值，池为空池）
#[cfg(test)]
pub(crate) fn test_shared_state(data_dir: std::path::PathBuf) -> ApiSharedState {
    ApiSharedState {
        pool: ApiPool::new(),
        wb_pool: ApiPool::new(),
        wb_enabled: std::sync::atomic::AtomicBool::new(true),
        wb_sanitize: std::sync::atomic::AtomicBool::new(true),
        wb_default_thinking: std::sync::atomic::AtomicBool::new(false),
        wb_tool_exec: std::sync::atomic::AtomicBool::new(false),
        wb_bg_downgrade: std::sync::atomic::AtomicBool::new(false),
        wb_longctx_downgrade: std::sync::atomic::AtomicBool::new(false),
        wb_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
        trae_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
        trae_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(0),
        wb_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(0),
        qoder_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(0),
        buddy_ai_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(0),
        buddy_ai_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
        buddy_ai_sticky_enabled: std::sync::atomic::AtomicBool::new(false),
        wb_pseudo_stream: std::sync::atomic::AtomicBool::new(false),
        buddy_ai_pseudo_stream: std::sync::atomic::AtomicBool::new(false),
        trae_pseudo_stream: std::sync::atomic::AtomicBool::new(false),
        wb_retry_budget: std::sync::atomic::AtomicU32::new(0),
        buddy_ai_retry_budget: std::sync::atomic::AtomicU32::new(0),
        pseudo_keepalive_secs: std::sync::atomic::AtomicU64::new(5),
        pseudo_ttft_fallback_secs: std::sync::atomic::AtomicU64::new(10),
        qoder_flash_free_rate: std::sync::atomic::AtomicBool::new(true),
        trae_enabled: std::sync::atomic::AtomicBool::new(true),
        qoder_pool: ApiPool::new(),
        qoder_enabled: std::sync::atomic::AtomicBool::new(true),
        qoder_identity: None,
        qoder_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
        qoder_sticky_enabled: std::sync::atomic::AtomicBool::new(false),
        qoder_sticky: wb_sticky::StickyStore::default(),
        qoder_sanitize: std::sync::atomic::AtomicBool::new(true),
        codearts_pool: ApiPool::new(),
        codearts_enabled: std::sync::atomic::AtomicBool::new(false),
        codearts_identity: None,
        codearts_hedge_threshold_ms: std::sync::atomic::AtomicU64::new(0),
        codearts_sticky_enabled: std::sync::atomic::AtomicBool::new(false),
        codearts_sticky: wb_sticky::StickyStore::default(),
        codearts_pool_sticky_ttl_secs: std::sync::atomic::AtomicU64::new(300),
        codearts_sanitize: std::sync::atomic::AtomicBool::new(true),
        buddy_ai_pool: ApiPool::new(),
        buddy_ai_enabled: std::sync::atomic::AtomicBool::new(false),
        trae_sticky: wb_sticky::StickyStore::default(),
        wb_sticky: wb_sticky::StickyStore::default(),
        buddy_ai_sticky: wb_sticky::StickyStore::default(),
        pool_sticky: Mutex::new(std::collections::HashMap::new()),
        custom_upstream_sticky: Mutex::new(std::collections::HashMap::new()),
        custom_lb_counters: Mutex::new(std::collections::HashMap::new()),
        model_cooldowns: Mutex::new(std::collections::HashMap::new()),
        buddy_ai_model_cooldowns: Mutex::new(std::collections::HashMap::new()),
        wb_account_model_cooldowns: Mutex::new(std::collections::HashMap::new()),
        buddy_ai_account_model_cooldowns: Mutex::new(std::collections::HashMap::new()),
        default_model: String::new(),
        data_dir: data_dir.clone(),
        total_requests: AtomicU64::new(0),
        inflight: Arc::new(AtomicU64::new(0)),
        active_uid: Mutex::new(None),
        last_error: Mutex::new(None),
        logger: ApiLogger::new(data_dir.join("logs")),
        debug_enabled: std::sync::atomic::AtomicBool::new(false),
        usage: Mutex::new(usage::UsageFile::default()),
        usage_dirty: Mutex::new(Vec::new()),
        wb_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
        wb_probe_ok: std::sync::atomic::AtomicI64::new(-1),
        buddy_ai_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
        buddy_ai_probe_ok: std::sync::atomic::AtomicI64::new(-1),
        trae_jwt_refresh: None,
        fallback_log_at: Mutex::new(std::collections::HashMap::new()),
        wb_mark_needs_relogin: None,
    }
}

impl ApiSharedState {
    /// 进入业务端点时获取并发 guard（§4.5）：inflight +1，Drop 时 -1。
    /// panic 展开 / 客户端断连（axum 丢弃 handler future）/ 流异常终止均兜底释放
    pub fn inflight_guard(&self) -> InflightGuard {
        InflightGuard::acquire(&self.inflight)
    }

    /// 伪流式开关判定（issue #213）：routes.rs 分流点用（无 WbView 上下文）。
    /// issue #241：Trae 池开关独立（trae_pseudo_stream），不在此函数内——
    /// Trae 分流点直接读该 AtomicBool
    pub fn pseudo_stream_on(&self, buddy_ai: bool) -> bool {
        let flag = if buddy_ai { &self.buddy_ai_pseudo_stream } else { &self.wb_pseudo_stream };
        flag.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 换号重试预算（issue #213 阶段2）：0 = 旧行为
    pub fn retry_budget(&self, buddy_ai: bool) -> u32 {
        let v = if buddy_ai { &self.buddy_ai_retry_budget } else { &self.wb_retry_budget };
        v.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 伪流式首字降级阈值秒（issue #213 P3-3）：0 = 关闭降级
    pub fn ttft_fallback_secs(&self) -> u64 {
        self.pseudo_ttft_fallback_secs
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 记录一次请求用量并原子落盘；写盘失败静默忽略，不影响主流程。
    /// `is_wb`：WB 上游路由的请求记入独立 wb_days 桶（与 Trae 侧分账，页面互不串数）
    #[allow(clippy::too_many_arguments)]
    pub fn record_usage(
        &self,
        is_wb: bool,
        model: &str,
        uid: &str,
        key_id: &str,
        ok: bool,
        is_stream: bool,
        duration_ms: u64,
        prompt_tokens: u64,
        completion_tokens: u64,
    ) {
        self.record_usage_ttfb(
            is_wb, model, uid, key_id, ok, is_stream, duration_ms, prompt_tokens,
            completion_tokens, None,
        );
    }

    /// 记录一次请求用量（带 TTFT，F-76①）：流式路径已知首字耗时（毫秒）时使用，
    /// 供用量页 P50/P95/TTFT 分位统计；`ttfb_ms=None` 等价 record_usage
    #[allow(clippy::too_many_arguments)]
    pub fn record_usage_ttfb(
        &self,
        is_wb: bool,
        model: &str,
        uid: &str,
        key_id: &str,
        ok: bool,
        is_stream: bool,
        duration_ms: u64,
        prompt_tokens: u64,
        completion_tokens: u64,
        ttfb_ms: Option<u64>,
    ) {
        let mut guard = self
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.record_ttfb(
            is_wb, model, uid, key_id, ok, is_stream, duration_ms, prompt_tokens,
            completion_tokens, ttfb_ms,
        );
        // 批次 C 削峰：只记内存 + 标脏，SQLite 落盘由 flusher（2s）/stop 时统一执行
        let bucket = if is_wb { usage::UsageBucket::Wb } else { usage::UsageBucket::Trae };
        let day = usage::today_key();
        drop(guard);
        self.usage_dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((bucket, day));
    }

    /// 记录一次请求用量（按桶，buddy-ai 档记账分区用，§3.1 硬约束 5）；落盘策略同 record_usage
    #[allow(clippy::too_many_arguments)]
    pub fn record_usage_bucket(
        &self,
        bucket: usage::UsageBucket,
        model: &str,
        uid: &str,
        key_id: &str,
        ok: bool,
        is_stream: bool,
        duration_ms: u64,
        prompt_tokens: u64,
        completion_tokens: u64,
    ) {
        self.record_usage_bucket_ttfb(
            bucket, model, uid, key_id, ok, is_stream, duration_ms, prompt_tokens,
            completion_tokens, None,
        );
    }

    /// 记录一次请求用量（按桶 + TTFT）：wb_route 池视图分流记账的唯一入口
    #[allow(clippy::too_many_arguments)]
    pub fn record_usage_bucket_ttfb(
        &self,
        bucket: usage::UsageBucket,
        model: &str,
        uid: &str,
        key_id: &str,
        ok: bool,
        is_stream: bool,
        duration_ms: u64,
        prompt_tokens: u64,
        completion_tokens: u64,
        ttfb_ms: Option<u64>,
    ) {
        let mut guard = self
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.record_in_ttfb(
            bucket, model, uid, key_id, ok, is_stream, duration_ms, prompt_tokens,
            completion_tokens, ttfb_ms,
        );
        // 批次 C 削峰：只记内存 + 标脏，SQLite 落盘由 flusher（2s）/stop 时统一执行
        let day = usage::today_key();
        drop(guard);
        self.usage_dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((bucket, day));
    }

    /// 记录一次自定义模型请求用量（独立 custom_days 桶，与 Trae/WB 侧分账）；
    /// uid 固定 "custom"，落盘策略与 record_usage 相同。
    /// `session`：请求级会话上下文（issue #149 P2）——同步直写 custom_sessions 流水
    /// （request_id 内部生成 uuid，纯 INSERT；写失败静默，不影响记账主路径）
    #[allow(clippy::too_many_arguments)]
    pub fn record_usage_custom(
        &self,
        model: &str,
        key_id: &str,
        ok: bool,
        is_stream: bool,
        duration_ms: u64,
        prompt_tokens: u64,
        completion_tokens: u64,
        session: &usage::CustomSessionCtx,
    ) {
        // day 先取定（同 record_usage_qoder）：用量行、流水行与标脏行共用同一日期键，
        // 杜绝跨零点时三者分裂到不同日期
        let day = usage::today_key();
        let mut guard = self
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.record_in(
            usage::UsageBucket::Custom,
            model, "custom", key_id, ok, is_stream, duration_ms, prompt_tokens, completion_tokens,
        );
        // 批次 C 削峰：同 record_usage_ttfb，仅标脏不落盘
        drop(guard);
        // issue #149 P2：请求级流水同步落库（静默，不影响记账主路径）
        let _ = crate::store::docs::custom_session_insert(
            &crate::store::db(&self.data_dir),
            &uuid::Uuid::new_v4().to_string(),
            &session.session_id,
            &session.uid,
            &day,
            chrono::Local::now().timestamp(),
            model,
            session.stage,
            &session.key_name,
            prompt_tokens as i64,
            completion_tokens as i64,
            duration_ms as i64,
            is_stream,
            ok,
            &session.preview,
        );
        self.usage_dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((usage::UsageBucket::Custom, day));
    }

    /// 记录一次上游缓存读 tokens 测量（M4 审查修复：DayStats 新增 cached_tokens
    /// 维度的旁路入口——record_usage 系列签名被 15+ 调用点依赖，不扩参；
    /// 上游未下发 usage 的调用方不调用本方法，0 值不入账不标脏）
    pub fn record_usage_cached(&self, bucket: usage::UsageBucket, cached: u64) {
        if cached == 0 {
            return;
        }
        let mut guard = self
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 入口取日（审查修复）：同请求的 cached_tokens 与请求统计落同一日期行
        let day = usage::today_key();
        guard.record_cached_in_on(bucket, &day, cached);
        drop(guard);
        self.usage_dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((bucket, day));
    }

    /// 记录一次缓存回查 tokens 测量（issue #251：get_session_usage 账单按
    /// session 差值对账的独立维度；input/cache 为同一账单快照的差值对，
    /// 构成回查口径命中率分子/分母；双 0 不入账不标脏，对齐 record_usage_cached）
    pub fn record_usage_reconciled(&self, bucket: usage::UsageBucket, input: u64, cached: u64) {
        if input == 0 && cached == 0 {
            return;
        }
        let mut guard = self
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 内部定日语义（注释修正，审查核对）：函数不接收日期参数，写入与标脏
        // 落盘共用本次调用经 today_key() 取得的同一日期键（跨零点不分裂）
        let day = usage::today_key();
        guard.record_reconciled_in(bucket, &day, input, cached);
        drop(guard);
        self.usage_dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((bucket, day));
    }

    /// 记录一次 Qoder 请求用量（独立 qoder_days 桶，与 Trae/WB/Custom 分账）；
    /// 与 WB 侧一致支持 TTFT 分位统计，落盘策略相同。
    /// `credits`/`original_credits`：上游 usage 中的积分测量（issue #82 T2），
    /// 上游未下发 usage 时传 (None, None) 不入账（不得伪造）
    /// `session`：请求级会话上下文（issue #82 问题5）——同步直写 qoder_sessions 流水
    /// （UPSERT：ON CONFLICT(request_id) DO UPDATE 且仅新 ts 覆盖旧行；
    /// 写失败静默，不影响记账主路径）
    #[allow(clippy::too_many_arguments)]
    pub fn record_usage_qoder(
        &self,
        model: &str,
        uid: &str,
        key_id: &str,
        ok: bool,
        is_stream: bool,
        duration_ms: u64,
        prompt_tokens: u64,
        completion_tokens: u64,
        // F-76① 同构 TTFT 入账（审查补齐）：首字耗时；无首字语义的失败（no-healthy/
        // identity 未达首字）传 None
        ttfb_ms: Option<u64>,
        credits: Option<f64>,
        original_credits: Option<f64>,
        session: &usage::QoderSessionCtx,
    ) {
        let day = usage::today_key();
        let mut guard = self
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.record_credits_qoder(model, &day, credits, original_credits);
        // 审查修复 G3：请求统计与上方 credits/下方会话流水共用入口取定的 day，
        // 不在写入路径二次取当日日期（跨零点会把同一请求分裂到两个日期行）
        guard.record_in_ttfb_on(
            usage::UsageBucket::Qoder,
            &day,
            model, uid, key_id, ok, is_stream, duration_ms, prompt_tokens, completion_tokens,
            ttfb_ms,
        );
        // 批次 C 削峰：同 record_usage_custom，仅标脏不落盘
        drop(guard);
        let _ = crate::store::docs::qoder_session_insert(
            &crate::store::db(&self.data_dir),
            &session.request_id,
            &session.session_id,
            uid,
            &day,
            session.ts,
            model,
            credits.unwrap_or(0.0),
            prompt_tokens as i64,
            completion_tokens as i64,
            duration_ms as i64,
            is_stream,
            ok,
            &session.preview,
            &session.record_id,
        );
        self.usage_dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((usage::UsageBucket::Qoder, day));
    }

    /// 记录一次 CodeArts 上游请求用量（独立 codearts_days 桶，与 Trae/WB/Qoder
    /// 侧分账）；uid 为 CodeArts 账号 id，落盘策略与 record_usage 相同。
    #[allow(clippy::too_many_arguments)]
    pub fn record_usage_codearts(
        &self,
        model: &str,
        uid: &str,
        key_id: &str,
        ok: bool,
        is_stream: bool,
        duration_ms: u64,
        prompt_tokens: u64,
        completion_tokens: u64,
        ttfb_ms: Option<u64>,
        session: &usage::CodeartsSessionCtx,
    ) {
        let day = usage::today_key();
        let mut guard = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        guard.record_in_ttfb_on(
            usage::UsageBucket::CodeArts,
            &day, model, uid, key_id, ok, is_stream, duration_ms,
            prompt_tokens, completion_tokens, ttfb_ms,
        );
        drop(guard);
        // 请求级流水：同步直写（幂等 UPSERT；写失败静默，不影响记账主路径）
        let _ = crate::store::docs::codearts_session_insert(
            &crate::store::db(&self.data_dir),
            &session.request_id,
            &session.session_id,
            uid,
            &day,
            session.ts,
            model,
            prompt_tokens as i64,
            completion_tokens as i64,
            duration_ms as i64,
            is_stream,
            ok,
            &session.preview,
        );
        self.usage_dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((usage::UsageBucket::CodeArts, day));
    }

    /// 排空用量脏队列并落盘（flusher 线程 2s 一次 + stop 时调用）。
    /// 按 (bucket, day) 去重后每桶只写一次 SQLite 事务；锁内只克隆快照，
    /// SQLite 写在锁外执行，避免拖住记账路径
    pub fn flush_usage_dirty(&self) {
        let dirty: std::collections::HashSet<(usage::UsageBucket, String)> = {
            let mut q = self
                .usage_dirty
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *q).into_iter().collect()
        };
        if dirty.is_empty() {
            return;
        }
        let snap: Vec<(usage::UsageBucket, String, usage::DayStats)> = {
            let guard = self.usage.lock().unwrap_or_else(|e| e.into_inner());
            dirty
                .into_iter()
                .map(|(b, d)| {
                    let stats = guard.day_stats(b, &d).cloned().unwrap_or_default();
                    (b, d, stats)
                })
                .collect()
        };
        let mut failed: Vec<(usage::UsageBucket, String)> = Vec::new();
        for (bucket, day, stats) in snap {
            if !usage::save_day(&self.data_dir, bucket, &day, &stats) {
                failed.push((bucket, day));
            }
        }
        if !failed.is_empty() {
            // 落盘失败：恢复脏标记由 flusher 下轮重试（R3），不静默丢当批数据
            self.usage_dirty
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(failed);
            self.logger.log_debug_line(
                "[WARN] 用量落盘失败（已恢复脏标记待重试）".to_string(),
            );
        }
    }

    /// 全量持久化收尾（服务 stop / 应用退出时调用）：
    /// 用量脏队列 + api_keys 计数 + API 日志队列一次性排空
    pub fn flush_pending_writes(&self) {
        self.flush_usage_dirty();
        api_keys::flush_dirty(&self.data_dir);
        self.logger.flush();
    }
}

/// 当前并发计数 RAII guard（统一网关 §4.5）：构造时 +1，Drop 时 -1。
/// 持有 Arc 克隆（'static + Send）——端点获取后作为参数移入执行路径，
/// 流式场景随 spawn 任务存续至流结束；不做下溢防护依赖"构造必 +1"配对语义
///
/// F-77 双维护扩展：取号成功后通过 `bind_account` 绑定账号级在途计数
/// （进入 +1 / Drop -1），实现 busy 让位 idle 的账号并发感知调度；
/// 未绑定时行为与原版完全一致（仅全局计数）
pub struct InflightGuard {
    counter: Arc<AtomicU64>,
    /// 账号级在途计数（F-77）：账号 uid → 计数器的共享句柄（存于 ApiPool）
    account: Option<Arc<std::sync::atomic::AtomicU32>>,
}

impl InflightGuard {
    pub fn acquire(counter: &Arc<AtomicU64>) -> InflightGuard {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        InflightGuard {
            counter: counter.clone(),
            account: None,
        }
    }

    /// F-77：取号成功后绑定账号在途计数（+1）；guard 存续至请求/流结束。
    /// 重复绑定（重试换号）时先解绑旧账号再绑新账号，计数不泄漏
    pub fn bind_account(mut self, acct: Arc<std::sync::atomic::AtomicU32>) -> InflightGuard {
        acct.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(old) = self.account.replace(acct) {
            old.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        self
    }

    /// TOCTOU 收紧版绑定（审查 P1-4）：仅当账号在途 < limit 时 CAS +1 并绑定，
    /// 返回是否绑定成功；limit = 0 视为未启用并发上限（无条件绑定）。
    /// 失败时 guard 保持原绑定不变，由调用方换下一候选（tried 已含该 uid，
    /// 轮换自然排除，不会无限循环）。CAS 循环消除「取号快照 → 绑定」窗口内
    /// 多请求同时通过 busy 过滤导致的同账号超载
    pub fn bind_account_cas(&mut self, acct: Arc<std::sync::atomic::AtomicU32>, limit: u32) -> bool {
        let mut cur = acct.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            if limit > 0 && cur >= limit {
                return false; // 在途已满：不绑定、不覆盖原账号绑定
            }
            match acct.compare_exchange_weak(
                cur,
                cur + 1,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        if let Some(old) = self.account.replace(acct) {
            old.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        true
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(acct) = self.account.take() {
            acct.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// 上游错误分类（与 Phase 1 冷却状态机对齐；T2.2 扩展 HardCredit/Forbidden）
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ErrKind {
    None,
    PlanLimit,
    SoftRate,
    SessionDead,
    NotFound,
    Server,
    Client,
    /// 积分耗尽（F-29 v1.2）：冷却到次日 04:00 自动恢复探测
    HardCredit,
    /// 403 封禁（F-29 v1.2）：禁用账号，标注需人工确认
    Forbidden,
    /// 付费受限（issue #145）：模型仅付费账号可用（如 Kimi K3.1 Pro），
    /// 属账号订阅档位与模型的固有不匹配——不冷却不禁用（note_error no-op），
    /// 由 routes 层换号重试；根治手段是渠道内单模型开关（TraeModelMeta.enabled）
    PaidRestricted,
}

impl ErrKind {
    /// 各类错误的冷却时长。注意 `PlanLimit` 的 12h 现在是**上限**而非定值：
    /// 额度按自然日重置，pool::note_error_until 取「12h」与「次日 04:00」的较早者
    ///（上游解冻时刻分支同样受次日 04:00 封顶，2026-12 审查 L-2），
    /// 避免额度凌晨已恢复却空锁到次日（历史事故：22:39 命中锁到次日 10:39）。
    pub fn cooldown_duration(self) -> std::time::Duration {
        match self {
            ErrKind::PlanLimit => std::time::Duration::from_secs(12 * 3600),
            // soft_rate：60s 短冷却（§3.9 ②）
            ErrKind::SoftRate | ErrKind::NotFound => std::time::Duration::from_secs(60),
            ErrKind::SessionDead => std::time::Duration::from_secs(24 * 3600),
            // 熔断基础时长 30m；指数递增在 pool::note_error 内按 cb_trips 计算
            ErrKind::Server => std::time::Duration::from_secs(30 * 60),
            ErrKind::Client => std::time::Duration::from_secs(10 * 60),
            // 由 note_error 特殊处理（次日 04:00 / 直接禁用 / no-op），无固定时长
            ErrKind::HardCredit
            | ErrKind::Forbidden
            | ErrKind::PaidRestricted
            | ErrKind::None => std::time::Duration::ZERO,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ErrKind::None => "none",
            ErrKind::PlanLimit => "PlanLimit",
            ErrKind::SoftRate => "SoftRate",
            ErrKind::SessionDead => "SessionDead",
            ErrKind::NotFound => "NotFound",
            ErrKind::Server => "Server",
            ErrKind::Client => "Client",
            ErrKind::HardCredit => "HardCredit",
            ErrKind::Forbidden => "Forbidden",
            ErrKind::PaidRestricted => "PaidRestricted",
        }
    }

    /// 账号级长冷却/禁用（issue #67，移植 main@36d628f）：该类错误应解绑账号的全部粘性绑定，
    /// 避免其他会话在 TTL 窗口内反复解析到不可用账号。SoftRate/Server/Client
    /// 等短冷却保留绑定（冷却过后会话可无缝续接）。
    pub fn unbinds_sticky(self) -> bool {
        matches!(
            self,
            ErrKind::HardCredit | ErrKind::SessionDead | ErrKind::Forbidden
        )
    }
}

/// 4001/model config is empty：模型在当前 function 下不可用（模型问题非账号问题）
/// 判定依据：SOLO 业务错误码 4001 或上游 message 关键字。
/// 注意边界：`"code":4001` 后必须紧跟非数字字符，避免误匹配 40012 等其它错误码
pub fn is_model_config_mismatch(text: &str) -> bool {
    let lower = text.to_lowercase();
    if lower.contains("model config is empty") {
        return true;
    }
    let is_code_4001 = |key: &str| {
        let bytes = lower.as_bytes();
        let key_bytes = key.as_bytes();
        let mut from = 0;
        while let Some(pos) = lower[from..].find(key) {
            let after = from + pos + key_bytes.len();
            let ok = bytes
                .get(after)
                .map_or(true, |b| !(b.is_ascii_digit() || *b == b'.'));
            if ok {
                return true;
            }
            from = after;
        }
        false
    };
    is_code_4001("\"code\":4001")
        || is_code_4001("\"code\": 4001")
        || is_code_4001("\"error_code\":4001")
        || is_code_4001("\"error_code\": 4001")
}

/// 积分耗尽短语表（issue #67，移植 main@36d628f）：与 wb_route::classify_wb_error 对齐。
/// 有意不含 "quota exceeded"——Trae 侧 4008 quota=频率限流（SoftRate 60s），
/// 归入 HardCredit（次日 04:00 冷却）会误杀
pub fn is_credit_exhausted_error(body: &str) -> bool {
    let lower = body.to_lowercase();
    lower.contains("insufficient credit")
        || lower.contains("积分不足")
        || lower.contains("额度不足")
}

/// 付费受限短语表（issue #145）：模型仅付费账号/付费套餐可用（如 Kimi K3.1 Pro）。
/// 命中 → PaidRestricted：不冷却账号（免费账号调度付费模型必败是固有不匹配，
/// 冷却 10 分钟只会白白缩减可用池），由 routes 层换号重试、管理端单模型开关根治。
/// 有意采用保守长短语（吸取 contains("plan") 误判 planned maintenance 的教训），
/// 且调用方排在显式配额信号（积分耗尽/1005 plan limit）之后，防
/// "plan limit exceeded, upgrade your plan" 类配额报文被归为付费受限
pub fn is_paid_restricted_error(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("requires a paid")
        || lower.contains("paid plan")
        || lower.contains("paid subscription")
        || lower.contains("upgrade to a paid")
        || lower.contains("仅限付费")
        || lower.contains("付费用户")
        || lower.contains("付费账号")
        || lower.contains("升级套餐")
        || lower.contains("套餐不支持")
}

/// cloud_agent（create_agent_task，issue #277）请求级错误短语：加密层/模板层
/// 拒绝与账号质量无关——错误 key（crypto decrypt failed / base64 decode failed）、
/// agent_version 非法（8000001 no user input prompt template）、不支持的 agent
/// （5100000）均不应冷却账号。代码取带引号的 JSON 键精确形态，且命中后检查
/// 紧邻后继字符不是 0-9（审查修复 E）：contains 子串会把 80000010 等更长码
/// 误判成 8000001，后继是数字说明命中的是更长码的一部分，跳过继续向后找
pub fn is_agent_v3_request_level_error(body: &str) -> bool {
    let lower = body.to_lowercase();
    let code_hit = |key: &str| -> bool {
        // 审查修复（L，2026-12-24）：补字符串值形态 `"code":"8000001"`——上游
        // 以字符串返回 code 时免冷却判定不应退化
        for form in [
            format!("\"code\":{key}"),
            format!("\"code\": {key}"),
            format!("\"code\":\"{key}\""),
        ] {
            let mut from = 0usize;
            while let Some(rel) = lower[from..].find(&form) {
                let after = from + rel + form.len();
                match lower[after..].chars().next() {
                    Some(c) if c.is_ascii_digit() => from = after,
                    _ => return true,
                }
            }
        }
        false
    };
    (lower.contains("crypto") && lower.contains("decrypt"))
        || lower.contains("base64 decode failed")
        || lower.contains("no user input prompt template")
        || lower.contains("unsupported agent")
        || code_hit("8000001")
        || code_hit("5100000")
}

/// 按 HTTP 状态码 + body 判定错误类别。
/// 注意（审查修复 2026-12-24 C）：agent-v3 请求级错误判定**已移出本函数**——
/// "unsupported agent" 等通用短语此前无差别作用于全部上游，wb 等其它池的账号
/// 级错误命中短语会被误判 ErrKind::None 不冷却、坏账号持续调度。Trae
/// cloud_agent 通道错误分类走 `classify_trae_error`（显式前置 agent-v3 检查）
pub fn classify_error(status: u16, body: &str) -> ErrKind {
    // 4001：模型问题非账号问题，不冷却账号
    if is_model_config_mismatch(body) {
        return ErrKind::None;
    }
    // 积分耗尽（issue #67）：短语命中 → 硬冷却，优先于状态码口径
    if is_credit_exhausted_error(body) {
        return ErrKind::HardCredit;
    }
    // 11140 账号级风控（issue #136 反馈）：账号被上游限制使用 → Forbidden
    // 禁用为内存态，无手动启用入口——申诉处理后重启应用或重新登录账号即随
    // 池快照重建恢复调度；优先于状态码口径，该错误以 HTTP 400 形态到达时
    // 默认 400 → Client 仅短冷却，账号会被持续调度每请求必败（port main 2fe9396）
    if retry::is_account_restricted_error(body) {
        return ErrKind::Forbidden;
    }
    // 1005：与 `is_trae_plan_restricted_body` / `has_plan_quota_phrase` 同源判定——
    // 精确匹配 JSON `"code"` 键（数字与字符串形态、容忍空白、防 10050 误撞）+
    // 账号配额短语（避免任意 "1005"/"plan" 字样误判）
    if (retry::contains_code_value(body, "1005") || plan_restricted_quoted_code(body, "1005"))
        && has_plan_quota_phrase(body)
    {
        return ErrKind::PlanLimit;
    }
    // 付费受限（issue #145）：排在显式配额信号之后，防配额报文误判；
    // 不冷却账号（PaidRestricted → note_error no-op）
    if is_paid_restricted_error(body) {
        return ErrKind::PaidRestricted;
    }
    // 4054「模型请求失败，请稍后重试」（issue #241）：上游模型侧瞬态过载，非
    // 账号质量问题 → SoftRate 60s 短冷却。原兜底 400 → Client 会误杀健康账号
    //（对齐 classify_wb_error/classify_wb_http_error 的 #212/#151 口径；Trae 池
    // 400+4054 的同号重试/换号已由 retry_plan 承担，这里只影响冷却归类）。
    // 置于显式配额/账号信号之后（审查修复）：复合文案（积分不足/账号受限等
    // 附带「请稍后重试」）不得被劫持改判软冷却，硬限额/禁用优先
    if retry::is_retry_later_error(body) {
        return ErrKind::SoftRate;
    }
    match status {
        401 => ErrKind::SessionDead,
        429 => ErrKind::SoftRate,
        404 => ErrKind::NotFound,
        s if s >= 500 => ErrKind::Server,
        s if s >= 400 => ErrKind::Client,
        _ => ErrKind::None,
    }
}

/// `"code": "<code>"` 字符串值形态匹配（与 `retry::contains_code_value` 互补，
/// 容忍键/冒号/值间空白差异，右引号边界防 `"10050"` 误撞）
fn plan_restricted_quoted_code(body: &str, code: &str) -> bool {
    const KEY: &str = "\"code\"";
    let mut rest = body;
    while let Some(pos) = rest.find(KEY) {
        let after_key = rest[pos + KEY.len()..].trim_start();
        if let Some(after_colon) = after_key.strip_prefix(':') {
            let after_colon = after_colon.trim_start();
            if let Some(after_open) = after_colon.strip_prefix('"') {
                if let Some(tail) = after_open.strip_prefix(code) {
                    if tail.starts_with('"') {
                        return true;
                    }
                }
            }
        }
        rest = &rest[pos + KEY.len()..];
    }
    false
}

/// 账号级 Plan 套餐配额耗尽短语（大小写不敏感）：
/// 仅匹配明确配额短语（`"plan limit"` / `"plan_limit"` / `"plan quota"`），
/// 避免宽泛 `"plan"` 误判 `"planned maintenance"` 等普通文案
fn has_plan_quota_phrase(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("plan limit")
        || lower.contains("plan_limit")
        || lower.contains("plan quota")
}

/// T9：Trae 上游模型套餐受限判定（裸 code=1005，实机复现 `glm-5.4` / `qwen4-max` 在健康账号上
/// 返回流内 `code=1005` 且 `msg` 为空，同秒同账号其他模型返回 200）。
/// 只有携带明确账号配额短语（`"plan limit"` / `"plan_limit"` / `"plan quota"`）的 1005
/// 才保留账号级 `ErrKind::PlanLimit` 12h 冷却；裸 1005 视为请求级「当前套餐不支持该模型」——
/// 不冷却账号、不池内换号、返回结构化 403 `plan_limit_exceeded`
pub fn is_trae_plan_restricted_error(code: i64, msg: &str) -> bool {
    code == 1005 && !has_plan_quota_phrase(msg)
}

/// T9：原始响应体（HTTP 4xx/5xx/非 SSE 形态）Trae 模型套餐受限判定，与
/// `is_trae_plan_restricted_error` 同源；兼容数字形态 `"code":1005` / `"code": 1005` 与
/// 字符串形态 `"code":"1005"`（带边界防 `"10050"` 误撞），且 body 不含账号配额短语
pub fn is_trae_plan_restricted_body(body: &str) -> bool {
    (retry::contains_code_value(body, "1005") || plan_restricted_quoted_code(body, "1005"))
        && !has_plan_quota_phrase(body)
}

/// T9：Trae 模型套餐受限（裸 code=1005）统一错误提示文案（供 routes.rs 与 sse.rs 复用）
pub(crate) fn format_trae_plan_restricted_msg(code: i64, msg: &str) -> String {
    let mut end = msg.len().min(300);
    while end > 0 && !msg.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "upstream code={} msg={}（该模型可能不在当前 Trae 套餐内；可换用其他模型或在管理面板禁用该模型）",
        code,
        &msg[..end]
    )
}

/// Trae cloud_agent 通道专用错误分类（issue #277，审查修复 2026-12-24 C）：
/// 先显式识别 agent-v3 请求级错误（加密层/key/模板/agent 形态问题，不冷却账号）
/// 与 403 access_rejected [U002]（端点策略级拒绝，与账号质量无关，不冷却），
/// 再走通用 `classify_error`。原 agent_v3 检查内嵌在通用 classify_error 中，
/// "unsupported agent" 等通用短语会让其它池（wb_route 等）的账号级错误被判
/// ErrKind::None 不冷却、坏账号持续调度——现仅 Trae 池错误分类点调用本函数
/// （routes.rs 流式/聚合两处 SwitchKey 分支；access_rejected 同理仅进本入口，
/// 通用 classify_error 的 403 兜底口径不变）
pub fn classify_trae_error(status: u16, body: &str) -> ErrKind {
    if is_agent_v3_request_level_error(body) {
        return ErrKind::None;
    }
    // issue #277 U002 形态：403 + access_rejected 属端点策略级拒绝，换号/冷却
    // 均无意义；routes.rs 调用点在 retry_plan 前置同判 Fatal 快速失败，此处按
    // status==403 门控兜底防误冷却——401/5xx 携带该短语仍走原口径
    //（SessionDead/Server 等冷却语义不丢失，审查修复 2026-12-24 二轮 M1）
    if status == 403 && retry::is_access_rejected_error(body) {
        return ErrKind::None;
    }
    // T9 防御性兜底：裸 code=1005（不含账号配额短语）属模型套餐受限，不冷却账号；
    // 含账号配额短语的 1005 不命中本分支，交下方 classify_error 保持 PlanLimit 语义
    if is_trae_plan_restricted_body(body) {
        return ErrKind::None;
    }
    classify_error(status, body)
}

/// 按 SOLO 业务错误码 + message 判定错误类别（流内 error 事件）
pub fn classify_solo_error(code: i64, msg: &str) -> ErrKind {
    let msg_lower = msg.to_lowercase();
    // 传输层读错误哨兵（M3 审查收口）显式归 Server：msg 携带上游 io 文本，
    // 关键词兜底可能误撞（如 "Too many open files" 命中下方 "exceeded"/
    // "too many" 类词 → SoftRate 60s），削弱读超时/慢上游的熔断恢复能力
    if is_transport_read_err(code, msg) {
        return ErrKind::Server;
    }
    // 4054 精确码（issue #241）：上游模型侧瞬态过载，非账号质量问题 → SoftRate
    // 60s 账号短冷却。原兜底 c>=400 → Client 10 分钟冷却会误杀健康账号（12 账号
    // 池遇单模型持续 4054 会被逐步误杀到 no healthy account）；对齐
    // classify_wb_error 的 #212/#151 口径
    if code == 4054 {
        return ErrKind::SoftRate;
    }
    // 1005 / PlanLimit 拆分（T9）：
    // ① 仅带明确账号配额短语（"plan limit" / "plan_limit" / "plan quota"）保留
    //   ErrKind::PlanLimit 12h 冷却（宽泛 contains("plan") 会误判 "planned maintenance"）；
    // ② 裸 code=1005（无上述短语，如 msg 为空）归请求级模型套餐受限 → ErrKind::None，
    //   不冷却账号、不池内换号（置于 4008/SoftRate 兜底之前防误伤）
    if has_plan_quota_phrase(msg) {
        return ErrKind::PlanLimit;
    }
    if is_trae_plan_restricted_error(code, msg) {
        return ErrKind::None;
    }
    // cloud_agent 请求级错误（issue #277）：8000001 prompt 渲染失败（agent_version
    // 非法等）、5100000 不支持的 agent——均为请求构造问题非账号问题，不冷却不换号
    if code == 8000001
        || code == 5100000
        || msg_lower.contains("no user input prompt template")
        || msg_lower.contains("unsupported agent")
    {
        return ErrKind::None;
    }
    // 4001: 模型配置不存在（model config is empty）→ 不冷却账号，是模型问题非账号问题
    if code == 4001 || msg_lower.contains("model config is empty") {
        return ErrKind::None;
    }
    // 积分耗尽（issue #67）：流内 message 短语 → 硬冷却（次日 04:00），
    // 避免落入 4008 SoftRate（60s）冷却后很快被再次选中、循环薅同一账号
    if is_credit_exhausted_error(msg) {
        return ErrKind::HardCredit;
    }
    // 付费受限（issue #145）：排在显式配额信号之后、4008 宽泛分支之前
    //（防 "exceeded" 等宽泛词把付费受限报文归为 SoftRate 误冷却）
    if is_paid_restricted_error(msg) {
        return ErrKind::PaidRestricted;
    }
    // 4008: 请求频率超限（quota exceeded）→ 60 秒短冷却，避免误杀
    if code == 4008
        || msg_lower.contains("quota")
        || msg_lower.contains("exceeded")
        || msg_lower.contains("rate")
    {
        return ErrKind::SoftRate;
    }
    // 短语兜底（issue #241，口径对齐 classify_wb_error）：code 未带 4054 的
    // 「模型请求失败，请稍后重试」形态 → SoftRate。置于关键词分支之后，避免
    // 复合文案（积分不足/token expired 等含「请稍后重试」）被劫持改判，
    // 硬限额/会话失效优先
    if retry::is_retry_later_error(msg) {
        return ErrKind::SoftRate;
    }
    match code {
        401 => ErrKind::SessionDead,
        429 => ErrKind::SoftRate,
        404 => ErrKind::NotFound,
        c if c >= 500 => ErrKind::Server,
        c if c >= 400 => ErrKind::Client,
        _ => ErrKind::Server,
    }
}

// ==================== 空完成识别（issue #57：影子风控） ====================

/// 空完成哨兵码：上游 HTTP 200 正常收流但零内容（影子风控静默拦截 / 上游异常）。
/// 取负数避免与上游业务码（正整数）冲突；SSE 转换层不发收尾帧、以该哨兵上抛，
/// 调用方按可重试失败换号处理（is_empty_completion 识别）
///
/// # 处置口径（有意按路径分轨，均为换号重试且 tried 集合有界无循环风险）
///
/// - **流式**（wb_route/routes 的 stream 路径）：不冷却、不透传、不绑定粘性——
///   流内判定可能受协议占位帧干扰（如 Responses 协议 created 帧），冷却从严
///   以免误伤健康账号；
/// - **聚合**（wb_aggregate/aggregate 路径）：note_error(Server) 短冷却——
///   整响应零内容判定最确凿，与既有「empty response」处置同口径；
/// - **toolexec**（wb_tool_exec_chat）：不冷却、补观测日志——多轮代执行按
///   换号自愈，日志接通「模板命中」反查通道（issue #57 迭代依赖）。
pub const EMPTY_COMPLETION_CODE: i64 = -9901;
pub const EMPTY_COMPLETION_MSG: &str =
    "empty completion: upstream returned a completed response with no content";

/// 判定是否空完成哨兵（流式转换层上抛 / 聚合响应零内容共用）
pub fn is_empty_completion(code: i64, msg: &str) -> bool {
    code == EMPTY_COMPLETION_CODE || msg.starts_with("empty completion:")
}

// ==================== 传输层掐断识别（issue #158 报错A，P2-1） ====================

/// 传输层掐断哨兵码：上游 h2 RST_STREAM / 连接重置等传输层错误掐断长流。
/// 与账号质量无关（classify_solo_error 对该码落 Server 仅为 rotating 计算
/// 兜底），调用方 routes 须在 classify 之前经 is_transport_cut 预检——
/// 不冷却、不解绑粘性、不计空完成指纹，按 sent_any 分流（就地收尾/换号）
pub const TRANSPORT_CUT_CODE: i64 = -9902;
pub const TRANSPORT_CUT_MSG_PREFIX: &str = "transport cut:";

/// 传输层掐断文案识别（issue #158 报错A：Trae 池 ~5min 长流被上游
/// RST_STREAM 掐断）。仅作用于 io::Error 的 Display 文本（reqwest/hyper
/// 传输层错误消息），不作用于上游业务错误消息——业务侧 4xx/5xx 文本即使
/// 含相近词也不会走到这里（读错误只可能来自传输层）。
/// issue #212：Windows 中文 locale 的连接重置文案为
/// 「远程主机强迫关闭了一个现有的连接。 (os error 10054)」，与英文
/// connection reset 同源，一并布防（中文不受 lowercase 影响，原文匹配）
/// issue #213：补齐 rustls/hyper TLS 层掐断形态——WB 池 ~5min 长流被
/// TLS 层静默掐断时报「cannot decrypt peer's message」（rustls 解密
/// 失败）或「error while decoding chunks」（hyper 分块解码失败）
pub fn is_transport_cut_text(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    text.contains("远程主机强迫关闭")
        || m.contains("os error 10054")
        || m.contains("rst_stream")
        || m.contains("rst stream")
        || m.contains("stream error")
        || m.contains("http2")
        || m.contains("h2 error")
        || m.contains("goaway")
        || m.contains("connection reset")
        || m.contains("broken pipe")
        || m.contains("connection closed before")
        || m.contains("cannot decrypt peer's message") // rustls 解密失败（issue #213 TLS 层掐断）
        || m.contains("error while decoding chunks") // hyper 解码失败（issue #213 流体截断）
}

/// 判定是否传输层掐断哨兵（对齐 is_empty_completion 双口径：码相等 ||
/// msg 前缀；sse 层上抛 / routes 消费共用）
pub fn is_transport_cut(code: i64, msg: &str) -> bool {
    code == TRANSPORT_CUT_CODE || msg.starts_with(TRANSPORT_CUT_MSG_PREFIX)
}

/// 传输掐断分类（issue #213 P3-2）：按哨兵 msg 派生 cut_kind，日志侧分类计数用。
/// tls_decrypt = rustls 解密失败（收到用当前密钥解不开的 TLS record——中间盒
/// 注入明文/record 截断拼接嫌疑，纯 TCP RST 报 ConnectionReset 不会进此桶）；
/// decode = hyper 分块解码失败（流体截断族）；other = 其余传输层形态
pub fn transport_cut_kind(msg: &str) -> &'static str {
    let m = msg.to_ascii_lowercase();
    if m.contains("decrypt") {
        "tls_decrypt"
    } else if m.contains("decoding chunks") {
        "decode"
    } else {
        "other"
    }
}

/// cut 日志 note 装饰（issue #213 P3-2）：原 msg 后附 `[cut_kind=…]` 后缀，
/// 日志按分类 grep 计数（api_*.log 的 error= 行）。流式路径请用
/// [`transport_cut_note_sent`] 附 sent 标记区分首字前/中途被掐
pub fn transport_cut_note(msg: &str) -> String {
    format!("{msg} [cut_kind={}]", transport_cut_kind(msg))
}

/// cut 日志 note 装饰（流式路径版）：附 `[cut_kind=… sent=…]`——sent=true 即
/// 中途被掐（用户可见卡死），false 即首字前被掐（换号重试层无感吞掉）
pub fn transport_cut_note_sent(msg: &str, sent_any: bool) -> String {
    format!(
        "{msg} [cut_kind={} sent={sent_any}]",
        transport_cut_kind(msg)
    )
}

/// 从 wb_upstream 读错误共享槽构建传输掐断哨兵（issue #158 P2-2）：
/// 竞速桥接/tracked 行源路径的读错误被 Box 擦拭类型后，wb_sse 层只见桥
/// EOF，路由层在 EOF 兜底处经此取出上抛。槽空返回 None（正常完成）
pub fn transport_cut_from_slot(
    slot: &crate::api_server::wb_upstream::ReadErrSlot,
) -> Option<(i64, String)> {
    crate::api_server::wb_upstream::take_read_error_slot(slot)
        .map(|e| (TRANSPORT_CUT_CODE, format!("{TRANSPORT_CUT_MSG_PREFIX} {e}")))
}

/// 传输层读错误（非掐断特征）哨兵码（M3 审查收口）：读错误若不命中掐断
/// 特征（如读超时 "timed out reading response"），不得按「账号无关掐断」
/// 免冷却处置——否则持续慢上游每轮都换号且永不冷却，绕过账号质量熔断。
/// 与 -9902 同样保证截断不得伪装成功，但走各池 Server 级错误口径
///（冷却账号/模型 + 换号或落账失败，由各池既有流内错误分支自然承接）
pub const TRANSPORT_READ_ERR_CODE: i64 = -9903;
pub const TRANSPORT_READ_ERR_MSG_PREFIX: &str = "transport read error:";

/// 判定是否传输层读错误哨兵（双口径同 is_transport_cut）
pub fn is_transport_read_err(code: i64, msg: &str) -> bool {
    code == TRANSPORT_READ_ERR_CODE || msg.starts_with(TRANSPORT_READ_ERR_MSG_PREFIX)
}

/// 读错误哨兵分类（与 Trae 池 sse.rs 流式路径的 `filter(is_transport_cut_text)`
/// 门控同口径，M3 审查收口）：命中掐断特征（RST_STREAM/连接重置等）→
/// -9902 掐断哨兵（账号无关：不冷却/不解绑/不计空完成指纹）；其余读错误
/// （读超时等）→ -9903 读错误哨兵（Server 口径，恢复熔断能力）
pub fn read_error_sentinel(text: &str) -> (i64, String) {
    if is_transport_cut_text(text) {
        (
            TRANSPORT_CUT_CODE,
            format!("{TRANSPORT_CUT_MSG_PREFIX} {text}"),
        )
    } else {
        (
            TRANSPORT_READ_ERR_CODE,
            format!("{TRANSPORT_READ_ERR_MSG_PREFIX} {text}"),
        )
    }
}

/// 从 wb_upstream 读错误共享槽构建读错误哨兵（issue #158 P2-2）：
/// 竞速桥接/tracked 行源路径的读错误被 Box 擦拭类型后，wb_sse 层只见桥
/// EOF，路由层在 EOF 兜底处经此取出上抛。槽空返回 None（正常完成）。
/// M3：经 read_error_sentinel 按特征分流掐断/普通读错误——此前任意
/// io::Error 一律升级 -9902，读超时也被按账号无关掐断免冷却
pub fn read_error_sentinel_from_slot(
    slot: &crate::api_server::wb_upstream::ReadErrSlot,
) -> Option<(i64, String)> {
    crate::api_server::wb_upstream::take_read_error_slot(slot).map(|e| read_error_sentinel(&e))
}

/// 聚合响应是否零内容（OpenAI chat / legacy text / Anthropic message 三形态）：
/// 无正文 + 无思考链 + 无工具调用即视为空完成（换号重试）。
/// legacy `message.function_call` 一并判定（防御性：聚合器当前会把
/// function_call 归一为 tool_calls，此处兜底防未来透传形态漏判）
pub fn aggregated_response_is_empty(r: &serde_json::Value) -> bool {
    // Anthropic message：顶层 content 块数组
    if let Some(blocks) = r.get("content").and_then(|c| c.as_array()) {
        return blocks.is_empty();
    }
    // OpenAI chat（message.content/reasoning_content/tool_calls/function_call）与
    // legacy text（choices[0].text）统一判定（缺字段视为空）
    let empty_at = |p: &str| -> bool {
        r.pointer(p)
            .and_then(|v| v.as_str())
            .map_or(true, str::is_empty)
    };
    empty_at("/choices/0/message/content")
        && empty_at("/choices/0/message/reasoning_content")
        && r.pointer("/choices/0/message/tool_calls")
            .and_then(|t| t.as_array())
            .map_or(true, |a| a.is_empty())
        && r.pointer("/choices/0/message/function_call")
            .map_or(true, serde_json::Value::is_null)
        && empty_at("/choices/0/text")
}

/// 流式上游 Agent：无总超时；连接 10s / 写 30s / 空闲读 300s，用于 SSE 流式对话
/// 注意：ureq 2.12 默认不读环境变量/系统代理（需显式 proxy-from-env feature），
/// 本 crate 未启用该 feature，天然直连，不会走本应用 127.0.0.1:8899 形成循环
pub fn streaming_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        // 空闲读超时仅约束单次 read 等待，SSE 正常流式（持续出包）不受影响；
        // 防止上游建立连接后长期不发数据，spawn_blocking 线程与客户端连接永久挂起。
        // 注意：timeout_read(Duration::from_secs(0)) 会触发 Rust std 的
        // "cannot set a 0 duration timeout" 错误，不能以 0 表示"禁用"
        .timeout_read(std::time::Duration::from_secs(300))
        .timeout_write(std::time::Duration::from_secs(30)) // 写超时 30s
        .timeout_connect(std::time::Duration::from_secs(10)) // 连接超时 10s
        .max_idle_connections(20)
        .max_idle_connections_per_host(20)
        .build()
}

/// 流式转发专用阻塞线程池（网关性能批次 D-1，线程隔离）：
/// 每条流（含 F-76 对冲请求）独占一个阻塞线程直至流结束（读空闲上限 300s）。
/// 若与鉴权中间件 / 短 IO 共用主 runtime 的 spawn_blocking 池（默认上限 512），
/// 并发流可将其耗尽，导致鉴权排队、整个网关级联卡死。
///
/// 本池独立于 Tauri 主 runtime：长流占满本池（上限 256）时，主池的
/// 鉴权 / /v1/models / 用量快照等短阻塞任务不受影响。池内闭包中的
/// `tokio::spawn`（keep-alive tick 等）调度到本 runtime 的 async worker。
pub fn stream_runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(256)
            .enable_all()
            .build()
            .expect("stream runtime 初始化失败")
    })
}

#[cfg(test)]
mod inflight_tests {
    use super::*;

    /// 正常路径：acquire/drop 配对，计数归零
    #[test]
    fn t01_guard_drop_decrements() {
        let c = Arc::new(AtomicU64::new(0));
        {
            let _g1 = InflightGuard::acquire(&c);
            let _g2 = InflightGuard::acquire(&c);
            assert_eq!(c.load(std::sync::atomic::Ordering::Relaxed), 2);
        }
        assert_eq!(c.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// panic 路径（§10 关键断言）：栈展开执行 guard Drop，计数不泄漏
    #[test]
    fn t02_guard_released_on_panic_unwind() {
        let c = Arc::new(AtomicU64::new(0));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = InflightGuard::acquire(&c);
            assert_eq!(c.load(std::sync::atomic::Ordering::Relaxed), 1);
            panic!("boom");
        }));
        assert!(result.is_err());
        assert_eq!(
            c.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "panic 展开时 guard Drop 必须释放计数"
        );
    }

    /// 审查 P1-4：CAS 绑定——未达上限绑定成功；已达上限拒绝且不覆盖原绑定；
    /// limit=0 视为未启用上限（无条件绑定）
    #[test]
    fn t04_bind_account_cas_respects_limit() {
        let c = Arc::new(AtomicU64::new(0));
        let acct = Arc::new(std::sync::atomic::AtomicU32::new(0));
        // 空闲账号：CAS 绑定成功，计数 +1
        let mut g = InflightGuard::acquire(&c);
        assert!(g.bind_account_cas(acct.clone(), 1));
        assert_eq!(acct.load(std::sync::atomic::Ordering::Relaxed), 1);
        // 已达上限（cur=1 >= limit=1）：拒绝，guard 原绑定保持（Drop 时减 1 归零）
        let mut g2 = InflightGuard::acquire(&c);
        assert!(!g2.bind_account_cas(acct.clone(), 1));
        assert_eq!(acct.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(g2.account.is_none(), "拒绝时不得覆盖/解绑原账号绑定");
        // limit=0：未启用上限，无条件绑定
        assert!(g2.bind_account_cas(acct.clone(), 0));
        assert_eq!(acct.load(std::sync::atomic::Ordering::Relaxed), 2);
        // 换绑 + Drop 配对：旧账号解绑、新账号随 Drop 释放
        drop(g);
        assert_eq!(acct.load(std::sync::atomic::Ordering::Relaxed), 1);
        drop(g2);
        assert_eq!(acct.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// ApiSharedState::inflight_guard 便捷方法配对生效
    #[test]
    fn t03_state_helper_pairs() {
        let dir = std::env::temp_dir().join(format!("twa_inflight_{}", std::process::id()));
        let state = ApiSharedState {
            pool: pool::ApiPool::new(),
            wb_pool: pool::ApiPool::new(),
            trae_enabled: std::sync::atomic::AtomicBool::new(true),
            qoder_pool: pool::ApiPool::new(),
            qoder_enabled: std::sync::atomic::AtomicBool::new(true),
            qoder_identity: None,
            qoder_hedge_threshold_ms: AtomicU64::new(0),
            qoder_sticky_enabled: std::sync::atomic::AtomicBool::new(false),
            qoder_sticky: wb_sticky::StickyStore::with_ns(wb_sticky::QODER_NS),
            qoder_sanitize: std::sync::atomic::AtomicBool::new(true),
            codearts_pool: pool::ApiPool::new(),
            codearts_enabled: std::sync::atomic::AtomicBool::new(false),
            codearts_identity: None,
            codearts_hedge_threshold_ms: AtomicU64::new(0),
            codearts_sticky_enabled: std::sync::atomic::AtomicBool::new(false),
            codearts_sticky: wb_sticky::StickyStore::default(),
            codearts_pool_sticky_ttl_secs: AtomicU64::new(300),
            codearts_sanitize: std::sync::atomic::AtomicBool::new(true),
            buddy_ai_pool: pool::ApiPool::new(),
            buddy_ai_enabled: std::sync::atomic::AtomicBool::new(false),
            buddy_ai_sticky: wb_sticky::StickyStore::with_ns(wb_sticky::BUDDY_AI_NS),
            buddy_ai_hedge_threshold_ms: AtomicU64::new(0),
            buddy_ai_sticky_enabled: std::sync::atomic::AtomicBool::new(false),
            buddy_ai_pool_sticky_ttl_secs: AtomicU64::new(300),
            buddy_ai_model_cooldowns: Mutex::new(std::collections::HashMap::new()),
            wb_account_model_cooldowns: Mutex::new(std::collections::HashMap::new()),
            buddy_ai_account_model_cooldowns: Mutex::new(std::collections::HashMap::new()),
            fallback_log_at: Mutex::new(std::collections::HashMap::new()),
            wb_mark_needs_relogin: None,
            buddy_ai_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
            buddy_ai_probe_ok: std::sync::atomic::AtomicI64::new(-1),
            wb_enabled: std::sync::atomic::AtomicBool::new(true),
            wb_sanitize: std::sync::atomic::AtomicBool::new(true),
            wb_default_thinking: std::sync::atomic::AtomicBool::new(false),
            wb_tool_exec: std::sync::atomic::AtomicBool::new(false),
            wb_bg_downgrade: std::sync::atomic::AtomicBool::new(false),
            wb_longctx_downgrade: std::sync::atomic::AtomicBool::new(false),
            wb_hedge_threshold_ms: AtomicU64::new(0),
            trae_hedge_threshold_ms: AtomicU64::new(0),
            trae_pool_sticky_ttl_secs: AtomicU64::new(0),
            wb_pool_sticky_ttl_secs: AtomicU64::new(0),
            qoder_pool_sticky_ttl_secs: AtomicU64::new(0),
            qoder_flash_free_rate: std::sync::atomic::AtomicBool::new(true),
            trae_sticky: wb_sticky::StickyStore::default(),
            wb_sticky: wb_sticky::StickyStore::default(),
            pool_sticky: Mutex::new(std::collections::HashMap::new()),
            custom_upstream_sticky: Mutex::new(std::collections::HashMap::new()),
            custom_lb_counters: Mutex::new(std::collections::HashMap::new()),
            model_cooldowns: Mutex::new(std::collections::HashMap::new()),
            wb_pseudo_stream: std::sync::atomic::AtomicBool::new(false),
            buddy_ai_pseudo_stream: std::sync::atomic::AtomicBool::new(false),
            trae_pseudo_stream: std::sync::atomic::AtomicBool::new(false),
            wb_retry_budget: std::sync::atomic::AtomicU32::new(0),
            buddy_ai_retry_budget: std::sync::atomic::AtomicU32::new(0),
            pseudo_keepalive_secs: std::sync::atomic::AtomicU64::new(5),
            pseudo_ttft_fallback_secs: std::sync::atomic::AtomicU64::new(10),
            default_model: String::new(),
            data_dir: dir.clone(),
            total_requests: AtomicU64::new(0),
            inflight: Arc::new(AtomicU64::new(0)),
            active_uid: Mutex::new(None),
            last_error: Mutex::new(None),
            logger: ApiLogger::new(dir.join("logs")),
            debug_enabled: std::sync::atomic::AtomicBool::new(false),
            usage: Mutex::new(usage::UsageFile::default()),
            usage_dirty: Mutex::new(Vec::new()),
            wb_probe_ts_ms: std::sync::atomic::AtomicI64::new(-1),
            wb_probe_ok: std::sync::atomic::AtomicI64::new(-1),
            trae_jwt_refresh: None,
        };
        {
            let _g = state.inflight_guard();
            assert_eq!(state.inflight.load(std::sync::atomic::Ordering::Relaxed), 1);
        }
        assert_eq!(state.inflight.load(std::sync::atomic::Ordering::Relaxed), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// issue #145 错误分类测试：付费受限（PaidRestricted）识别与排序防误判
#[cfg(test)]
mod classify_tests {
    use super::*;

    /// 付费受限长短语命中与保守性（不含付费语义的报文不误判）
    #[test]
    fn t01_paid_restricted_phrases() {
        assert!(is_paid_restricted_error(
            "This model requires a paid subscription to use."
        ));
        assert!(is_paid_restricted_error("请升级套餐后再使用该模型"));
        assert!(is_paid_restricted_error("该模型仅限付费用户使用"));
        // 保守性：宽泛 "plan" 字样不命中（吸取 contains("plan") 误判 planned
        // maintenance 的教训）
        assert!(!is_paid_restricted_error("planned maintenance"));
        assert!(!is_paid_restricted_error("plan limit exceeded"));
    }

    /// classify_error：付费受限在状态码兜底（403/400 → Forbidden/Client）之前
    /// 识别——否则免费账号调度付费模型会被 403/400 兜底误冷却
    #[test]
    fn t02_error_paid_restricted_before_status_fallback() {
        assert_eq!(
            classify_error(403, "model requires a paid subscription"),
            ErrKind::PaidRestricted
        );
        assert_eq!(
            classify_error(400, "该模型仅限付费账号使用"),
            ErrKind::PaidRestricted
        );
    }

    /// 排序防误判①：显式配额信号（积分耗尽 / 1005 plan limit）优先于付费受限，
    /// "plan limit exceeded, upgrade your plan" 类配额报文不误归付费受限
    #[test]
    fn t03_explicit_quota_signals_win_over_paid_restricted() {
        assert_eq!(
            classify_error(400, "insufficient credit, upgrade your plan"),
            ErrKind::HardCredit
        );
        assert_eq!(
            classify_error(
                400,
                "{\"code\":1005,\"message\":\"plan limit exceeded, upgrade your plan\"}"
            ),
            ErrKind::PlanLimit
        );
        assert_eq!(
            classify_solo_error(1005, "plan limit exceeded, upgrade your plan"),
            ErrKind::PlanLimit
        );
    }

    /// 排序防误判②：classify_solo_error 付费受限检查在 4008 宽泛分支
    /// （contains "quota"/"exceeded"/"rate"）之前，防付费报文误归 SoftRate（60s）
    #[test]
    fn t04_solo_paid_restricted_before_generic_quota() {
        assert_eq!(
            classify_solo_error(0, "该模型仅限付费用户使用，请升级套餐"),
            ErrKind::PaidRestricted
        );
        // 对照：无付费短语的 exceeded 报文仍按既有口径归 SoftRate
        assert_eq!(classify_solo_error(4008, "quota exceeded"), ErrKind::SoftRate);
        // M3 审查收口：读错误哨兵显式归 Server——io 文本关键词不得把 -9903
        // 误降级 SoftRate（现实样本 "Too many open files" 命中 "exceeded" 类词）
        assert_eq!(
            classify_solo_error(-9903, "transport read error: Too many open files"),
            ErrKind::Server
        );
        assert_eq!(
            classify_solo_error(-9903, "transport read error: length limit exceeded"),
            ErrKind::Server
        );
    }

    /// 冷却语义：零时长（note_error no-op 的前置约定）、标识串、不解绑粘性
    #[test]
    fn t05_paid_restricted_cooldown_semantics() {
        assert_eq!(
            ErrKind::PaidRestricted.cooldown_duration(),
            std::time::Duration::ZERO
        );
        assert_eq!(ErrKind::PaidRestricted.as_str(), "PaidRestricted");
        assert!(!ErrKind::PaidRestricted.unbinds_sticky());
    }

    /// 4054「模型请求失败，请稍后重试」（issue #241）：流内 solo 分类器补
    /// 瞬态识别 → SoftRate 60s 短冷却，替换原 c>=400 → Client 10 分钟误杀
    #[test]
    fn t06_solo_4054_retry_later_soft_rate() {
        // 精确码
        assert_eq!(classify_solo_error(4054, "模型请求失败，请稍后重试。"), ErrKind::SoftRate);
        assert_eq!(classify_solo_error(4054, ""), ErrKind::SoftRate);
        // 短语兜底（code 未带 4054 的形态）
        assert_eq!(
            classify_solo_error(0, "模型请求失败，请稍后重试"),
            ErrKind::SoftRate
        );
        // 数字边界：40540 不误撞（落既有 c>=500 → Server 保守口径，对齐 wb_route 测试）
        assert_eq!(classify_solo_error(40540, "x"), ErrKind::Server);
        // 排序防误判：硬限额优先于短语兜底（SessionDead 类在 solo 分类器走 code
        // 兜底而非短语表，msg 仅有 token expired 词时未命中短语 → code 0 → Server
        // 保守口径；短语的复合文案劫持防护由积分耗尽分支覆盖）
        assert_eq!(classify_solo_error(0, "insufficient credit, 请稍后重试"), ErrKind::HardCredit);
    }

    /// classify_error HTTP 路径（issue #241）：400 + 4054 报文 → SoftRate 短冷却，
    /// 对齐 classify_wb_http_error 的 #212/#151 口径
    #[test]
    fn t07_http_4054_retry_later_soft_rate() {
        assert_eq!(
            classify_error(400, "{\"code\":4054,\"msg\":\"模型请求失败，请稍后重试。\"}"),
            ErrKind::SoftRate
        );
        // 数字边界：40540 归 400 → Client 既有口径
        assert_eq!(classify_error(400, "{\"code\":40540}"), ErrKind::Client);
        // 排序防误判（审查修复回归）：复合文案（积分不足/账号受限附带「请稍后
        // 重试」）硬限额/禁用优先，不被 4054 短语劫持改判软冷却
        assert_eq!(
            classify_error(400, "insufficient credit, 请稍后重试"),
            ErrKind::HardCredit
        );
        assert_eq!(
            classify_error(400, "账号已被限制使用，请稍后重试"),
            ErrKind::Forbidden
        );
        // 纯 4054 短语（无 code 键形态）仍命中软冷却
        assert_eq!(classify_error(400, "模型请求失败，请稍后重试"), ErrKind::SoftRate);
    }
}

#[cfg(test)]
mod transport_cut_kind_tests {
    use super::*;

    /// issue #213 P3-2：cut 分类——rustls 解密失败 / hyper 解码失败 / 其余形态
    #[test]
    fn t01_cut_kind_classification() {
        assert_eq!(
            transport_cut_kind(
                "transport cut: cannot decrypt peer's message: invalid AEAD tag",
            ),
            "tls_decrypt"
        );
        assert_eq!(
            transport_cut_kind("transport cut: Error while decoding chunks"),
            "decode"
        );
        // 大小写混合形态（is_transport_cut_text 已 lowercase，此处防御直调）
        assert_eq!(
            transport_cut_kind("transport cut: CANNOT DECRYPT PEER'S MESSAGE"),
            "tls_decrypt"
        );
        // 既有 h2/RST 形态归 other（此前一直存在，非 #213 新形态）
        assert_eq!(
            transport_cut_kind("transport cut: http2 stream error RST_STREAM"),
            "other"
        );
    }

    /// issue #213 P3-2：note 装饰——后缀含分类与 sent 标记，原文保留可 grep
    #[test]
    fn t02_cut_note_decorated() {
        let msg = "transport cut: cannot decrypt peer's message";
        let note = transport_cut_note(msg);
        assert!(note.starts_with(msg));
        assert!(note.contains("[cut_kind=tls_decrypt]"));
        let note_sent = transport_cut_note_sent(msg, true);
        assert!(note_sent.contains("[cut_kind=tls_decrypt sent=true]"));
        let note_pre = transport_cut_note_sent(msg, false);
        assert!(note_pre.contains("[cut_kind=tls_decrypt sent=false]"));
    }

    /// issue #213 P3-3：首字降级阈值默认 10（0 = 关闭），热切换访问器直读
    #[test]
    fn t03_ttft_fallback_default_10() {
        let dir = std::env::temp_dir().join(format!("twa_ttft_{}", std::process::id()));
        let state = test_shared_state(dir);
        assert_eq!(state.ttft_fallback_secs(), 10);
        state
            .pseudo_ttft_fallback_secs
            .store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(state.ttft_fallback_secs(), 0);
    }
}

#[cfg(test)]
mod agent_v3_request_level_tests {
    use super::*;

    /// issue #277：cloud_agent 请求级错误——key/模板/agent 形态问题不冷却账号
    #[test]
    fn t01_request_level_errors_none_kind() {
        // 加密层拒绝（错误 key）：HTTP 400 形态（Trae 池专用分类入口）
        assert_eq!(classify_trae_error(400, "crypto decrypt failed"), ErrKind::None);
        // 明文误投（base64 层拒绝）
        assert_eq!(
            classify_trae_error(400, "{\"error\":\"base64 decode failed\"}"),
            ErrKind::None
        );
        // agent_version 非法（v4 → 8000001，SSE 流内 error 事件形态）
        assert_eq!(
            classify_solo_error(
                8000001,
                "no user input prompt template found for agent type: solo_agent",
            ),
            ErrKind::None
        );
        // 不支持的 agent（5100000）
        assert_eq!(classify_solo_error(5100000, "unsupported agent type"), ErrKind::None);
        // 数字边界：18000001 等其它码不得误匹配
        assert!(is_agent_v3_request_level_error("\"code\":8000001"));
        assert!(!is_agent_v3_request_level_error("\"code\":18000001"));
        // 审查修复（E）回归：更长码不得被子串误匹配（后继数字字符判定）
        assert!(!is_agent_v3_request_level_error("\"code\":80000010"));
        assert!(!is_agent_v3_request_level_error("\"code\": 18000001"));
        assert!(!is_agent_v3_request_level_error("\"code\":51000001"));
        // 后继非数字（逗号/引号/结尾/空格形态）仍正常命中
        assert!(is_agent_v3_request_level_error(
            "{\"code\":8000001,\"message\":\"no user input\"}"
        ));
        assert!(is_agent_v3_request_level_error("\"code\":8000001"));
        assert!(is_agent_v3_request_level_error("\"code\": 8000001"));
        assert!(is_agent_v3_request_level_error("\"code\":5100000"));
        // 审查修复（L，2026-12-24）：字符串值形态同样命中（后继数字判定不受影响）
        assert!(is_agent_v3_request_level_error("\"code\":\"8000001\""));
        assert!(!is_agent_v3_request_level_error("\"code\":\"18000001\""));
        // 既有口径不回归：401 会话失效仍冷却
        assert_eq!(classify_error(401, "unauthorized"), ErrKind::SessionDead);
        assert_eq!(classify_solo_error(4054, "模型请求失败"), ErrKind::SoftRate);
        // 审查修复（2026-12-24 C）回归：agent_v3 检查已移出通用 classify_error——
        // 其它池（wb 等）错误体命中通用短语不得免冷却（400 兜底 Client），仅
        // Trae 池专用入口 classify_trae_error 判 None
        assert_eq!(classify_error(400, "unsupported agent"), ErrKind::Client);
        assert_eq!(classify_error(400, "crypto decrypt failed"), ErrKind::Client);
        assert_eq!(classify_trae_error(400, "unsupported agent"), ErrKind::None);
        assert_eq!(classify_trae_error(401, "unauthorized"), ErrKind::SessionDead);
        // issue #277 U002 形态：403 + access_rejected 属端点策略级拒绝 → None
        // 不冷却（routes.rs 调用点在 retry_plan 前置同判 Fatal 快速失败）；
        // 通用 classify_error 的 403 兜底 Client 口径不变
        assert_eq!(
            classify_trae_error(403, r#"{"code":4011,"message":"access_rejected [U002]"}"#),
            ErrKind::None
        );
        // 审查修复（2026-12-24 二轮 M1）回归：门控判定——非 403 携带该短语不触发
        // None，SessionDead/冷却语义不丢失
        assert_eq!(
            classify_trae_error(401, r#"{"code":4011,"message":"access_rejected [U002]"}"#),
            ErrKind::SessionDead
        );
        assert_eq!(classify_error(403, "access_rejected"), ErrKind::Client);
        assert_eq!(classify_trae_error(403, "forbidden"), ErrKind::Client);
    }

    /// T9：Trae 裸 code=1005（模型套餐受限）vs 账号级 PlanLimit 拆分回归：
    /// - 裸 1005（msg 为空或不含账号配额短语）归请求级 `ErrKind::None`，不冷却账号；
    /// - 带 `"plan limit"` / `"plan_limit"` / `"plan quota"` 的 1005 仍归 `ErrKind::PlanLimit`；
    /// - `is_trae_plan_restricted_body` 覆盖数字/字符串形态与数字边界（防 10050 误撞）；
    /// - `classify_trae_error` 对裸 1005 响应体返回 `ErrKind::None`（不落 Client/PlanLimit）
    #[test]
    fn t04_trae_bare_1005_plan_restricted_vs_plan_limit() {
        // 1. 裸 1005（msg 为空）→ 请求级 ErrKind::None，非 PlanLimit
        assert!(is_trae_plan_restricted_error(1005, ""));
        assert_eq!(classify_solo_error(1005, ""), ErrKind::None);

        // 2. 1005 + 无账号配额短语的普通消息（即使含 exceeded/rate 也不误落 SoftRate/PlanLimit）
        assert!(is_trae_plan_restricted_error(1005, "some other message"));
        assert_eq!(classify_solo_error(1005, "some other message"), ErrKind::None);
        assert!(is_trae_plan_restricted_error(1005, "model quota exceeded"));
        assert_eq!(classify_solo_error(1005, "model quota exceeded"), ErrKind::None);

        // 3. 带账号配额短语的 1005 仍保留 ErrKind::PlanLimit（大小写不敏感）
        for msg in [
            "plan limit exceeded",
            "PLAN LIMIT reached",
            "plan_limit",
            "PLAN_LIMIT_EXCEEDED",
            "plan quota",
            "Daily Plan Quota exhausted",
        ] {
            assert!(
                !is_trae_plan_restricted_error(1005, msg),
                "含账号配额短语不得判为模型套餐受限: {msg}"
            );
            assert_eq!(
                classify_solo_error(1005, msg),
                ErrKind::PlanLimit,
                "含账号配额短语应保留 PlanLimit: {msg}"
            );
        }

        // 非 1005 错误码不命中 is_trae_plan_restricted_error
        assert!(!is_trae_plan_restricted_error(4008, ""));
        assert!(!is_trae_plan_restricted_error(10050, ""));

        // 4. is_trae_plan_restricted_body 形态与边界校验
        assert!(is_trae_plan_restricted_body(r#"{"code":1005}"#));
        assert!(is_trae_plan_restricted_body(r#"{"code": 1005, "message": ""}"#));
        assert!(is_trae_plan_restricted_body(r#"{"code": "1005", "message": ""}"#));
        assert!(is_trae_plan_restricted_body(r#"{"code":"1005","msg":"not available"}"#));
        // 含账号配额短语 → false
        assert!(!is_trae_plan_restricted_body(
            r#"{"code":1005,"message":"plan limit exceeded"}"#
        ));
        assert!(!is_trae_plan_restricted_body(
            r#"{"code":1005,"message":"PLAN_LIMIT"}"#
        ));
        assert!(!is_trae_plan_restricted_body(
            r#"{"code":"1005","message":"plan quota reached"}"#
        ));
        // 数字边界防护：10050 不误撞 1005
        assert!(!is_trae_plan_restricted_body(r#"{"code":10050,"message":""}"#));
        assert!(!is_trae_plan_restricted_body(r#"{"code":"10050","message":""}"#));

        // 5. classify_trae_error HTTP 路径：裸 1005 归请求级（非 PlanLimit/非 Client/Server）；
        //    带账号配额短语的 1005（含 plan quota / 字符串 "1005" / 冒号空白）保持 PlanLimit；
        //    10050 数字边界不得误判 PlanLimit
        for status in [400u16, 403, 500] {
            let kind = classify_trae_error(status, r#"{"code":1005,"message":""}"#);
            assert_eq!(
                kind,
                ErrKind::None,
                "status={status} 裸 1005 不得冷却账号"
            );
            assert_ne!(kind, ErrKind::PlanLimit);
            assert_ne!(kind, ErrKind::Client);
            assert_ne!(kind, ErrKind::Server);
            assert_eq!(
                classify_trae_error(status, r#"{"code":"1005","message":""}"#),
                ErrKind::None
            );
        }
        for (status, body) in [
            (400u16, r#"{"code":1005,"message":"plan limit exceeded"}"#),
            (403u16, r#"{"code":1005,"message":"plan quota reached"}"#),
            (500u16, r#"{"code":1005,"message":"plan quota reached"}"#),
            (400u16, r#"{"code":"1005","message":"plan limit exceeded"}"#),
            (403u16, r#"{"code":"1005","message":"plan limit exceeded"}"#),
            (400u16, r#"{"code" : 1005, "message": "plan limit exceeded"}"#),
        ] {
            assert_eq!(
                classify_trae_error(status, body),
                ErrKind::PlanLimit,
                "classify_trae_error status={status} body={body} 应命中 PlanLimit"
            );
            assert_eq!(
                classify_error(status, body),
                ErrKind::PlanLimit,
                "classify_error status={status} body={body} 应命中 PlanLimit"
            );
        }
        for status in [400u16, 403, 500] {
            let body = r#"{"code":10050,"message":"plan limit"}"#;
            assert_ne!(
                classify_trae_error(status, body),
                ErrKind::PlanLimit,
                "10050 不得误判 PlanLimit (classify_trae_error status={status})"
            );
            assert_ne!(
                classify_error(status, body),
                ErrKind::PlanLimit,
                "10050 不得误判 PlanLimit (classify_error status={status})"
            );
        }
    }
}
