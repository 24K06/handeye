# HandEye 隐私声明与本地数据说明

> 适用版本：0.0.1。本项目为个人自用工具，只做该做的事：你说的、当前窗口的、你配置服务商要的。

## 我们发送什么、发给谁

| 数据 | 什么时候 | 发给谁 |
|---|---|---|
| 语音转文字的结果（文本） | 你按住快捷键说话（或开启持续聆听且叫了唤醒词）之后 | 你自己在 `settings.toml` 配的**听写服务**（默认 OpenAI 兼容 `/audio/transcriptions`） |
| 当前窗口摘要 + 截图 | 确定性门控判定需要问模型时（100% 确定时不发） | 你自己配的**操作模型**（默认 OpenAI 兼容地址） |
| 发送 / 删除 / 付款等高危动作 | 必须先经你点确认，确认前不执行 | 不外发，只在本机等你点 |

- **不会**把数据发给上述两个服务商以外的任何地方。
- **不内置**任何模型、不本地常驻大模型、不做后台音频上传；空闲时不采集、不上传。
- 截图只在内存里用，**默认不落盘**；关闭设置窗即释放 WebView2（`msedgewebview2.exe` 进程退出）。
- 顶部小球窗口设置了不进截图（`WDA_EXCLUDEFROMCAPTURE`），避免把提示画进给模型的截图里。

## 凭证怎么存

- 模型的 Key 只从**环境变量**读（变量名写在 `settings.toml`，例如 `HANDEYE_API_KEY`、`HANDEYE_STT_API_KEY`），**不写进 settings.toml**。
- 可选：`handeye secret set <名字>` 用 **Windows DPAPI**（按当前 Windows 账号加密）存到 `secrets/<名字>.dpapi`，明文不落盘、不回显；`handeye secret status` 只看名字。
- 日志、崩溃记录、崩溃转储、发布包里都不含明文凭证；脱敏规则命中 `token/key/password/secret/authorization/pat/Authorization: Bearer` 等。

## 本地留下什么

| 文件 | 内容 | 保留 |
|---|---|---|
| `logs/system.log`、`operation.log`、`ai.log` | 只记时间、动作、长度、结果；默认**不记语音原文、不记输入文字**（`[log] text = true` 才记原文，仍先脱敏） | 单文件 64KB，滚动保留 3 份（超限旧文件删除） |
| `logs/run-*.jsonl` | 每次运行一份 JSONL（时间/相对毫秒/级别/模块/事件/消息），字段齐；语音与打字默认只记字数 | 单卷 16MB 换卷；按 `keep_days`（默认 14 天）与 `max_total_mb`（默认 100MB）清理 |
| `usage/usage.jsonl` | 只记时间、动作名、字符数（无内容） | 超过 7 天自动删除（启动时和 `handeye usage prune` 执行） |
| `logs/crashes.jsonl` | 只记时间、版本、线程、代码位置、脱敏后的原因首段（仅 ASCII，不含语音/屏幕内容） | 封顶 1MB，写满后从最新一条重新开始；随诊断包导出 |
| `secrets/*.dpapi` | DPAPI 加密的 Key | 你 `handeye secret remove` 或手动删 |
| `backups/` | `restore` 前自动备份的旧配置 | 手工清理 |
| `exports/让AI帮你改.txt` | 导出给 AI 的配置文本（不含 Key 值） | 手工清理 |

- 全部日志类文件都在诊断导出器登记（`logging::DIAGNOSTIC_REGISTRY`）；导出超 256KB 时只按体积淘汰登记为可淘汰的日志。
- `handeye check` 会做一次日志凭证扫描（明文凭证命中应为 0）。

## 第三方依赖

| 依赖 | 用途 | 说明 |
|---|---|---|
| `windows`（官方 windows-rs 绑定） | 调 Win32 / UIA / GDI / DPAPI / 低级键鼠钩子 | 只开必要 feature，不引全家桶 |
| `webview2-com` + `windows` 0.62 | 设置窗内嵌 WebView2 | 仅设置窗文件使用；需系统 WebView2 运行时（Windows 11 自带，Win10 需装 Evergreen） |

不引入其他第三方库；JSON、PNG、WAV、base64、HTTP 都自带实现（HTTP 用系统自带 `curl.exe`）。

## 目标平台行为适配

- 支持 Windows 10 2004+ / Windows 11 x64；进程设为 Per-Monitor DPI Aware v2，保证 UIA 矩形与截图坐标一致。
- `WDA_EXCLUDEFROMCAPTURE` 在旧版 Windows 10 可能无效，此时小球会出现在截图里——已知限制。
- WebView2 缺失时打开设置窗会明确提示，不会崩溃。
- 关闭设置窗后不保留 WebView2 进程；未打开设置窗时进程数为 0。

## 你的权利

- 随时删除 `logs/`（含运行日志与 `crashes.jsonl`）、`usage/`、`secrets/`、`backups/` 下任意文件，程序不依赖它们运行。
- 换机迁移：只需带上 `settings.toml`、`prompts/system.txt`，Key 重新设置即可。
