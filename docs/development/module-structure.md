# 模块结构与依赖约定

新增或移动代码时按这里执行。目标是高内聚、低耦合：每个文件只管一件事，依赖方向单一。

## 先记住三条

1. 依赖只能向下：上层用下层，同层之间不互相引用，子模块不引用父模块。
2. Rust 非测试代码不写通配导入（`use super::*`、`use x::*`），用到什么名字就在文件头写什么。
3. 前端的方向是 components → hooks → utils，视图组件不直接调用后端。

## Rust 约定

- 引用兄弟模块的东西，从定义它的模块导入（`super::sibling::name`），不经过父模块转手。父模块只转出 crate 其他部分真正用到的名字。
- 只被一个模块使用的类型和常量，放进那个模块，不放“公共区”。
- 可见性按实际使用确定：模块内用的保持私有，兄弟或父模块要用的写 `pub(super)`。
- 测试模块里的 `use super::*` 不受限制。
- 定义在子模块里的 Tauri command，在 `main.rs` 里按真实路径注册（例如 `commands::account::capture_current`），所以该子模块是 `pub(crate) mod`。原因：普通的 `use` 转出带不走 `#[tauri::command]` 生成的隐藏宏。
- 只被 `#[cfg(windows)]` 或 `#[cfg(target_os = "macos")]` 代码使用的导入，自己也要带同样的 `#[cfg]`。否则在另一个平台上是未使用导入，CI 会失败。
- 读取设置值的纯判断函数放在 `settings`（例如 `settings/remote_control.rs`），不要放在使用方，否则会在 `accounts` 和 `codex_launcher` 之间造成循环依赖。
- 启动子进程时隐藏控制台窗口用 `codex_launcher::hide_command_window`（定义在 `codex_launcher/shell.rs`），`codex_app_server` 也用它，不再各写一份。
- `config.toml` 的逐行解析与格式化（`find_root_table_index`、`root_assignment`、`table_bounds`、`format_toml_string`）只在 `codex_config` 里实现，多开实例的 `instance_config` 直接复用（2026-09-23 删除了它的逐字副本；`table_bounds` 接收完整的 `[table]` 行）。
- 读写文件、枚举或结束进程、访问网络、调用 `open::that` 的 Tauri command 写成 `async fn`，工作交给 `blocking_task::run_blocking`。原因见下方“Tauri command 的执行线程”。

## Tauri command 的执行线程（2026-09-23）

- 依据：tauri-macros 2.6.3 对不带 `async` 的 command 生成 `body_blocking`，函数在 WebView 的 IPC 回调里同步执行，这个回调在 UI 主线程上（Tauri 文档同样写明非 async command 在主线程执行）；执行期间窗口不响应。`open` 5.4.4 的 `open::that` 在 Windows 上会启动 `powershell.exe` 并等它退出。
- 做法：`blocking_task::run_blocking(action, task)` 用 `spawn_blocking` 执行 `task`，调用线程只等结果。任务 panic 或被取消时返回 `{action}任务异常…`，并记 `command_blocking_task_error`（`action`、原始 JoinError）。release 配置是 `panic = "abort"`，panic 会直接结束进程，这条分支在 release 下只剩运行时关闭时的取消。`State<'_, Arc<…>>` 先 `Arc::clone` 再移入任务。前端 `invoke` 本来就返回 Promise，`desktopApi.js` 不用改。
- 已改为 async 的 command：账号的 `capture_current`、`import_refresh_token`、`delete_account`、`switch_account`、`switch_api_mode`；Codex 的 `open_codex_app_instance`、`show_codex_app_instance`、`get_codex_app_instance_status`、`set_codex_proxy_env_enabled`、`set_codex_remote_control_enabled`、`set_codex_remote_control_account_id`、`restart_open_ides`、`discard_ide_snapshot`；通用的 `get_store`、`get_settings`、`update_settings`、`set_codex_model_instructions_enabled`、`open_data_dir`、`open_external_url`、`open_codex_config_toml`、`list_brand_voice_files`、`dismiss_update_version`。原有 async command 里的重复 JoinError 处理（账号 4 个、`get_current_codex_app_processes`、`get_codex_remote_control_status`、重启）改用同一个 helper。会话管理的 10 个 command 原来各自 `spawn_blocking` 并带一份不记日志的错误转换，2026-10-17 也改用 `run_blocking`。
- 保持同步的 command：只读内存或环境变量的 `get_app_version`、`get_data_dir`、`get_refresh_all_status`、`get_dev_log_entries`、`oauth_submit_callback`；只调剪贴板的 `copy_text`；`install_update` 安装后进程直接退出，本地无法验证换线程后的安装流程。`oauth_start`、`oauth_cancel` 用 `#[tauri::command(async)]`，本来就不在主线程。`refresh_all_quotas` 会读 `accounts.json`，属于额度模块，本次没改。
- 注意：这些命令以前在主线程上逐个执行，现在可以并发。`accounts.json` 与 `settings.json` 的读改写没有加锁；后台额度刷新和 watcher 本来就与命令并发，这不是新出现的竞争，但命令之间的并发是新的。
- 验证：`cargo test blocking_task` 覆盖任务在调用线程之外执行、错误原样返回、panic 转成错误；完整 `cargo test`、Clippy all-targets、fmt 通过。没有真实运行界面。

2026-10-17 按 [dev-preview.md](dev-preview.md) 的做法隔离真实运行：上面列出的 8 个可安全调用的命令（`get_store`、`get_settings`、`update_settings`、`get_codex_app_instance_status`、`list_brand_voice_files`、`set_codex_proxy_env_enabled`、`set_codex_model_instructions_enabled`、`dismiss_update_version`）都返回 `ok: true`，字段与前端读取的一致，沙盒 `logs/codex-switch-errors.jsonl` 没有 `command_blocking_task_error`。

2026-11-27 在本机交互桌面开发版实测 `show_codex_app_instance`（worker 线程 `SetForegroundWindow`）：分别在账号页与 API 页打开独立 `ChatGPT.exe` 窗口，先切回 Codex Switch 开发窗口置前，再点击“打开独立 Codex”，Win32 `GetForegroundWindow` 均切至对应独立实例进程，界面提示成功且无 `codex_app_multi_open_show_window_error`；将账号页独立窗口最小化后再次点击同样恢复并置前（`IsIconic` 由 `true` 变为 `false`）。

## Rust 各模块的分层

箭头左边可以使用右边，反过来不行。顶层模块之间没有循环依赖。

- **session_manager**：`session_manager.rs`（命令入口）→ `delete`（永久删除）、`preview`、`transfer`（导入导出）、`status`（归档）、`legacy_migration` → `catalog`（会话列表）→ `state_db` → `rollout`、`zip` → `codex_home`（目录布局与路径规则）→ `backup` → `model`、`util`。
- **usage_stats**：`usage_stats.rs`（命令、刷新编排、每分钟的后台刷新）→ `scan`、`aggregate`、`bills`（逐条账单查询）→ `db`、`codex_logs`（只读 Codex 自己的日志库，取首个输出时间）→ `records`（读 rollout 里的 `token_usage_record`）、`sources`、`pricing` → `model`。
- **codex_sessions**：`codex_sessions.rs`（I/O 锁、provider 解析、同步入口）→ `state_threads` → `rollouts`、`global_state` → `support`。`.codex-global-state.sqlite`（兼容旧版 `.codex-global-state.json`）只通过 `codex_sessions` 读写，`session_manager` 通过 `codex_sessions::remove_thread_ids_from_global_state` 清理线程残留（`session_manager` 依赖 `codex_sessions`，反向不行）。
- **codex_launcher**：`codex_launcher.rs` 是命令层。其下 `codex_app_open` → `codex_app_watcher`、`remote_control`、`cdp`、`process_control` → `shell`；`codex_app_instances` → `desktop_install`、`instance_config`；`remote_control` → `backend_status`；`proxy_env`、`ide_snapshot` 各自独立。`codex_app_watcher` 不依赖 `codex_app_instances`，桌面兼容状态由命令层取好后传入；`codex_launcher.rs` 可单向将 `codex_computer_use` 的轻量保活回调注入 watcher。
- **codex_computer_use**：`codex_computer_use.rs`（命令入口、I/O 锁、inspect/clear/restore 编排与 Unified CUA `.mcp.json` 保活）→ `discovery`、`markdown_patch`、`browser_js_patch`、`unified_mcp_patch` → `model`；不依赖 `codex_launcher`。
- **quota → accounts**：单向依赖。`accounts::usage` 属于账号领域，`quota` 是建立在它上面的调度层，这个边界不要动。

用量统计以 Codex 写下的每次 API 响应用量（`token_usage_record`，按 `response_id` 去重）为唯一数据来源，写入时同时累加到按小时和全部时间的汇总表，汇总时只读汇总表和窗口边缘的逐条记录，不再有内存缓存。改读取、计价或汇总时，任何写入都必须经过 `db::insert_record`，否则汇总表和逐条记录会对不上。一次刷新的全部写入在同一个事务里完成，汇总成功后才提交，失败时整体回滚，详见 [usage-stats.md](usage-stats.md)。

## 前端

- 大页面按“控制器 + 视图区块 + 纯函数”组织。控制器管状态、后端调用和事件；视图区块只接收 props；纯函数放 `utils/`。
  - 会话管理：控制器 `components/SessionManagerPage.jsx`，视图区块在 `components/session/`，纯函数在 `utils/sessionManager.js`，跨页面保留的状态在 `hooks/useSessionManagerState.js`。
  - API 模式：控制器 `components/ApiModePage.jsx`，测试结果的展示在 `components/api/`，整理与格式化在 `utils/apiTestView.js`。
  - 降智测试（API 配置和订阅账号共用）：题目和判分在 `utils/intelligenceTests.js`，发题、勾选和结果状态在 `hooks/useIntelligenceTests.js`，题目清单在 `components/IntelligencePanel.jsx`；API 入口在 `components/api/ApiCheckModal.jsx`，订阅入口是 `components/SubscriptionIntelligenceModal.jsx`，由 `components/AccountsPage.jsx` 打开；跨页面保留的结果、勾选和预检弹窗当前页在 `components/AppMainView.jsx`。
  - `App.jsx` 只做装配；Codex 多实例的状态与操作在 `hooks/useCodexAppInstances.js`。
- 视图区块自己调用 `useI18n()`，不通过 props 传 `t`；其余依赖都走 props。
- `utils/errors.js` 引用 `i18n` 属于对基础层的依赖，不算越界。
- `styles/visual-refresh.css` 是最后加载的改版层。能安全并回原文件的规则已经并回（提交 `ef77759`），剩下的并回后会改变样式或无法验证，保持原样。

## 日志

- 后端运行日志只走 `app_log::log_event`（或 `log_event_once`），不用 `eprintln!`：正式版是 `windows_subsystem = "windows"` 的窗口程序，没有控制台，stderr 的内容会全部丢失。唯一的例外是日志文件本身写不进去时的那一行。测试代码不受限制。
- 数据目录 `logs/` 下两个文件，都是一行一个 JSON（`timestamp`、`version`、`pid`、`event`、`level`、`details`），各自 5MB 轮转一次、保留一代：
  - `codex-switch-errors.jsonl`：事件名以 `_error` 结尾的失败事件。
  - `codex-switch-events.jsonl`：时间线。失败事件加上 `app_log::TIMELINE_EVENTS` 里的关键事件（`level: info`），例如重启 Codex、结束进程树、会话同步完成与状态库摘要、多开、远程控制自动关闭、订阅更新。每次用户操作或状态变化才记一条，按定时器触发的事件（watcher 60 秒一次的打开处理、同步预检查）不进时间线。要看某个失败之前发生了什么，读这个文件。
- 新增关键事件时，加进 `TIMELINE_EVENTS` 和 `EVENT_MESSAGES`（开发日志里的中文说明）；先确认它不会按定时器反复触发。不在任何名单里的事件只是细粒度步骤，不落盘也不显示。
- 事件详情要写判断依据：错误原文、HTTP status/code、原始响应的开头（`app_log::truncate_for_log`，HTTP 正文截到 300 字符，命令输出每路截到 2000 字符）、处理方式（`handling`，例如 `skipped`、`use_defaults`）。账号只记 `app_log::account_label` 给出的前 8 位，不记完整 profile id（末尾是邮箱）、邮箱或 token。本机文件路径照原样记录。
- 命令输出（例如 taskkill）按系统 OEM 代码页解码后再记录，中文 Windows 上是 GBK；只有任何代码页都解不开的字节才保留为 base64。
- 按分钟、按秒轮询的路径（watcher 扫描、当前账号额度同步、会话用量扫描、token 统计、状态读取）用 `log_event_once`：同一事件加同一详情在一次运行里只记一次，避免持续失败时刷满日志。
- 开发日志窗口（debug 构建）显示失败事件、时间线事件和 `DEV_ONLY_EVENTS`，详情一律原样显示，来源按事件名前缀归类。

## 怎么验证

- Rust：在 `src-tauri/` 下运行 `cargo fmt --check`、`cargo test`、`cargo clippy --all-targets -- -D warnings`。macOS 的代码本地编不了，以 CI 的 `Check Tauri (macos-latest)` 为准。
- 前端：`npm run check`，包含语法与敏感信息检查、i18n 检查、前端测试（`npm test`，即 `scripts/test-*.mjs`）和构建。
- 前端测试只覆盖少数组件和 hook，不覆盖样式，也不覆盖会话管理、API 模式等页面的交互。所以改样式要在真实渲染下对比改动前后的计算样式；重构页面要对比改动前后的 DOM 和后端调用（2026-09-17 拆分三个大页面时的做法，见提交 `59d1044`、`eaa61f4`、`da9a065`）。
- 从页面里拆出子组件时，用 TypeScript 检查器（`checkJs`，不加载 DOM 类型库）找未定义的名字，避免 `status`、`name` 这类浏览器全局变量掩盖漏传的 prop。
- 大改之后，按 [dev-preview.md](dev-preview.md) 在隔离环境里真实运行一遍。
