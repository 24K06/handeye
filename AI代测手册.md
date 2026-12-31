# HandEye AI 代测手册 v2（全量完整版，给在 Windows 上代测的 AI 看）

你的任务：在一台 Windows 10 2004+ / Windows 11 x64 的电脑上，按本手册对 HandEye **从构建到全链路完整测一遍**，把**实际命令输出**整理成 `AI代测报告.md` 交给用户。这是第二版：v1（提交 `51f9b90`，D1–D14）首轮已 13/14 PASS + R1/R2 PASS，其结论仍然有效；v2 覆盖 T-039 之后接入的全部链路（常驻主循环、29 动作路由、界面链、模型上下文链、运维链），并以本版为准。

> **版本基线（2027-01-01）**：适用提交 ≥ `ca51163`。v1 的 D4（release suite 崩溃）已修复（`panic = "unwind"`，提交 `95f6c93`）；v1 表格里「未接入主流程」的项（手势、打字窗、标注层、假桌面 20 条等）在本版全部有可跑命令。TLS 已换 Windows 系统自带 schannel（不再打包 rustls），release 包体积硬线 **≤ 1.0MB**。

## 0. 硬规矩（先读完再动手）

1. **只读验收，不改产品代码**：不要修改仓库里的源码/脚本/配置模板，不要 `git commit`、`git push`、不要发版、不要上传任何东西。
2. **不要用用户的真实数据目录**：所有会写文件的命令都用隔离目录。每个新开的 PowerShell 窗口都要重新设：
   ```powershell
   $env:HANDEYE_ROOT = "$env:TEMP\handeye-ai-test"
   ```
   不要用仓库根目录当 `HANDEYE_ROOT`，不要在仓库根目录跑 `handeye restore`。
3. **不要执行 `handeye run ... --execute`**，也不要运行任何会真的点击/拖动用户桌面的命令。dry-run（不带 `--execute`）随便跑。唯一例外：C5 允许用 SendKeys 只发 **F8** 和 **Esc** 两个键（它们只作用于 HandEye 自己的热键/打字窗，不碰桌面）。
4. **不要读/打印 Key**：不打印环境变量里的 Key，不打开用户 `secrets/`；只用 `handeye secret` 自己造测试值。
5. **不编造**：结论只写命令真实输出；条件不具备就记 `BLOCKED` 并写清缺什么。
6. 会花时间的测试（180 秒空闲清场、30 分钟 `watch`、`lightweight`）先告诉用户预计时长再跑，不要静默等待。
7. 真模型 Key 只在用户明确给过（环境变量已配）时才用于 R 系列；`spend_limit_usd` 先调小再跑花费相关项，避免真花钱。
8. 报告写到仓库根目录 `AI代测报告.md`（未跟踪文件，不要提交）。

## A. 环境与构建

```powershell
Set-Location C:\handeye      # 以实际路径为准
$env:HANDEYE_ROOT = "$env:TEMP\handeye-ai-test"
Remove-Item -Recurse -Force $env:HANDEYE_ROOT -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $env:HANDEYE_ROOT | Out-Null

python scripts\check_env.py          # A1
cargo build --release                # A2 → target\release\handeye.exe
(Get-Item .\target\release\handeye.exe).Length   # A3 包体积
$exe = ".\target\release\handeye.exe"
```

- **A1** PASS：`check_env.py` 的 JSON `"failed": 0`。
- **A2** PASS：构建退出码 0。
- **A3** PASS：`handeye.exe` ≤ 1048576 字节（**1.0MB 硬线**）。记 `size_mb`。若超线记 FAIL（这是 T-038 的硬标准）。

## B. 自检命令（全部 AI 可跑）

| 编号 | 命令 | PASS 条件 | 记什么 |
|---|---|---|---|
| B1 | `& $exe check` | `CHECK ok=6 fail=0 secret_hits=0` | 整行 |
| B2 | `& $exe --selftest` | `SELFTEST_OK rotations_present=true ... exported=...`，无 `SELFTEST_FAIL` | 整行 |
| B3 | `& $exe suite` | 6 行 `SUITE_CASE ... ok`，`SUITE total=6 passed=6 failed=0`（**release 下必须过**，v1 的 D4 已修复） | `SUITE` 行 |
| B4 | `& $exe prompt` | 输出非空、无 `{{`/`{preferences}` 残留标记；`$env:HANDEYE_ROOT\prompts\` 下有 4 个场景文件 | 文件名列表 |
| B5 | `& $exe mic` | `MIC devices=N peak_level=...`（无设备时 `error=` 也要如实记） | 整行 |
| B6 | `& $exe idle --seconds 5` | `IDLE_DONE seconds=5`；`logs\run-*.jsonl` 新增且含 `idle start` | 整行 |
| B7 | `& $exe watch --idle 3 --seconds 5 --fps 30` | `WATCH ... idle_frames=0 rate=27~33 after_stop_frames=frames lost=0` | 整行 |
| B8 | `& $exe bench` | `BENCH_OK pages=10 hits=10/10 ... p50_ms=... p90_ms=...`，退出码 0；有 10 行表格 | 整行 + p50/p90 |
| B9 | `& $exe start-menu 记事本 计算器 画图 命令提示符 文件资源管理器 控制面板 任务管理器 设置 Microsoft Edge Google Chrome Word Excel PowerPoint 微信 QQ 网易云音乐 Visual Studio Code 计算器 截图工具 邮件` | 输出逐个 `FOUND 名字=路径` / `MISS 名字`，最后 `STARTMENU_OK n/20`，**n ≥ 18**（退出码 0） | `STARTMENU_OK` 行 + MISS 清单 |
| B10 | `& $exe export` | `EXPORT_OK files=N dir=...`；`$env:HANDEYE_ROOT\diagnostic_export\` 下：`logs\` 含 `run-*.jsonl` 与 `crashes.jsonl`（跑过 B3 后）、`settings.toml`、`prompts\` 4 个文件、`MANIFEST.txt` 列出全部文件与脱敏规则 | `EXPORT_OK` 行 + MANIFEST 关键行 |
| B11 | `"test-value-123" \| & $exe secret set demo` → `secret status` → `secret remove demo` | `SECRET_SAVED`→`SECRET_STORED count=1`→`SECRET_REMOVED`→`count=0`；`secrets\demo.dpapi` 搜不到明文 | 各行 |
| B12 | `python scripts\diagnostics.py` | `REGISTERED=... COVERAGE=100.0% SECRET_HITS=0` | 两行 |
| B13 | `& $exe restore` | 打印 `RESTORE file=...`；`settings.toml` 与 `prompts\` 4 文件回默认；`backups\restore_*\` 有备份 | 关键行 |

## C. 常驻主循环（`handeye daemon`）

1. **C1 启动**：`Start-Process -FilePath $exe -ArgumentList "daemon" -RedirectStandardOutput "$env:TEMP\daemon_out.txt" -RedirectStandardError "$env:TEMP\daemon_err.txt"`。
   PASS：**≤ 3 秒**输出文件里出现 `UI_READY state=idle`；小球出现在屏幕顶部。记启动耗时。
2. **C2 单实例**：立刻再跑 `& $exe daemon`。
   PASS：第二个进程打印 `UI_ALREADY_RUNNING woken=true` 后退出，`(Get-Process handeye).Count` 为 1。
3. **C3 空闲不占麦**：daemon 空转 60 秒后查日志。
   PASS：`logs\run-*.jsonl` 里 `mic open` 条数为 **0**（没人说话就不开麦）。
4. **C4 空闲 180 秒回待命**：让 daemon 继续跑满 180 秒无操作，然后查 `run-*.jsonl`。
   PASS：出现恰好 **1 条** `idle clear`，之后无其他阶段日志。可把等待与 C5 排队做，省时间。
5. **C5 热键→开麦→松手→丢话提示（SendKeys，只许 F8/Esc）**：
   ```powershell
   Add-Type -AssemblyName System.Windows.Forms
   [System.Windows.Forms.SendKeys]::SendWait("{F8}")   # 按下（等待 2 秒）
   [System.Windows.Forms.SendKeys]::SendWait("{F8}")   # 松开
   ```
   PASS：`run-*.jsonl` 依次出现 `hotkey down`、`mic open`、`mic close`；没说话时 3 秒内小球状态条出现一句人话（「麦克风没有声音…」类），日志有 `voice silent hint=...`。再来一轮：按下 F8 后等 3 秒按 Esc——记录行为（Esc 只对打字窗生效；对在听状态无影响为正常）。
6. **C6 热重启**：daemon 活着时往 `$env:HANDEYE_ROOT\settings.toml` 末尾追加一行注释保存，等 3–5 秒。
   PASS：3 秒内 `system.log`/`run-*.jsonl` 出现 `worker restart reason=settings`，进程 Id 不变（界面不闪不退）；重复 3 次，每次恰好 1 条 `worker restart`。
7. **C7 关闭**：托盘退出或 `Stop-Process handeye`。
   PASS：进程退出，无残留 `(Get-Process handeye)`。

## D. 29 动作路由与执行

1. **D1 dry-run 29/29 不丢**：把仓库 `docs` 或 `defaults` 之外的 29 个动作举例（见 `src/action.rs` 的 `NAMES`/`example()`，或直接用下面命令逐个验证）——更简单的做法：写一个 `mock29.sse`（UTF-8 无 BOM），把 29 个动作的 JSON 逐个放进 `data: {"choices":[{"delta":{"content":"<动作JSON>"}}]}` 块里，块间空行，末尾 `data: [DONE]`；然后：
   `& $exe run "回归" --mock "$env:HANDEYE_ROOT\mock29.sse"`
   PASS：输出 **29 行** `ACTION ...`（dry-run 不碰键鼠），每个动作名（double_click、drag、annotate、reply…）各出现一次，**没有任何动作被静默丢掉**。退出码 0。
2. **D2 手势时序与安全拒做**：单测已覆盖（落点 ≤2px 20/20、提权/换窗/换屏/遮挡 12/12），命令行复核：
   `cargo test gesture_ executor::tests::gesture -- --test-threads=1`（或全量见 H1）。
   PASS：相关用例全部 `ok`。
3. **D3 真手势 / 真执行**（真人看着）：需要 `--execute` 与真模型，**AI 不跑**，进 U 清单。

## E. 界面链与日志

1. **E1 打字窗 / 音量条 / 标注层 / 说 3 句上屏**：要点小球「输入」、要真人说话与真模型，**AI 不跑**，进 U 清单。
2. **E2 六段耗时 laps（间接验证）**：用户说过话之后（或代测报告注明等用户跑完 C5+真话），查 `run-*.jsonl`：
   PASS：每完成一句任务恰好 1 条 `laps task=voice|typed wake_ms=... listen_ms=... first_word_ms=... first_action_ms=... execute_ms=... total_ms=...`，六段之和 = total；取消的任务无 laps。（AI 若只跑过 C5 无任务完成，此项记 BLOCKED 等用户。）
3. **E3 标注跟踪日志**：有标注期间 `run-*.jsonl` 出现 `track add id=...`；挪动/走丢/回来有 `track moved|lost|back`。（依赖 U 项产生标注后复核日志，AI 可只做日志复核。）

## F. 模型与上下文链（要真 Key；未给 Key 全部记 BLOCKED）

先在 `$env:HANDEYE_ROOT\settings.toml` 把 `[budget] spend_limit_usd` 改成 `0.000001`（防止真花钱），并把 `[model] service_api` 依次设为 `responses` / `chat` / `messages`（`base` 与 Key 环境变量按用户给的来）：

1. **F1 三家协议真发**：`& $exe daemon` 起着，用 C5 的 F8 说一句（需要人说话则记 BLOCKED）；**纯命令行替代**：`& $exe run "打开记事本" --mock ...` 不走真网络，不算 F1。若用户已授权真 Key 且允许说话，三家各 1 次：PASS = 日志 `model done api=responses|chat|messages text_chars>0`。
2. **F2 台账**：发过话后查 `$env:HANDEYE_ROOT\data\costs.jsonl`。
   PASS：每次任务 1 条（含 model/tokens_in/tokens_out/usd 字段）。
3. **F3 超预算拒发**：`spend_limit_usd=0.000001` 下真发一次。
   PASS：日志 `budget denied ...`，小球/界面给出人话，`costs.jsonl` **不**新增。
4. **F4 超时重试 / 400 去参 / previous 链 / 偏好 / 先想一步**：单测已覆盖（CI），命令行只能真网复核；无真服务时记 BLOCKED，注明用例名与 CI 结果。

## G. 崩溃、脱敏与隐私

1. **G1 崩溃记录（release）**：跑 B3 后查 `%TEMP%\handeye_fault_crash_*\logs\crashes.jsonl`（最新目录）。
   PASS：文件存在，每行 JSON 含 `at/version/thread/place/what`，无中文原文；**进程不 0xC0000409**（suite 正常收尾）。
2. **G2 语音原文开关**：默认 `[log] text` 关：`run-*.jsonl` 只有 `"chars":N`；打开 `text = true` 重跑 C5 后出现（脱敏后的）原文，但**始终没有明文 Key**（B12 `SECRET_HITS=0`）。
3. **G3 导出包无明文凭证**：对 B10 的 `diagnostic_export\` 目录跑 `scripts\diagnostics.py` 或全文搜 `sk-`/`ghp_`/`Bearer `。
   PASS：命中 0。

## H. 稳定性与全量回归

1. **H1 全量单测**：`cargo test -- --test-threads=1`
   PASS：离线步 `test result: ok. ≥387 passed; 0 failed`（基线见 CI run；`snapshot::real_*` 2 条在无头会话失败记 BLOCKED，其余必须过）。
2. **H2 交叉检查**：`cargo check --tests`（Windows 本机即原生）0 错。
3. **H3 30 分钟观察**：`& $exe watch --idle 0 --seconds 1800 --fps 30`，跑前后各记 `(Get-Process handeye).WorkingSet64`。
   PASS：`WATCH rate≈30 lost=0`；内存增量 ≤5%（≤96MB）。
4. **H4 100 次任务回基线**：要真模型连跑 100 次，**AI 不跑**，进 U 清单。

## U. 只能用户本人测的清单（AI 一律记「待用户」）

| 项 | 为什么 AI 测不了 |
|---|---|
| 按住真热键说真话（热键 ≤100ms 球变、松手 ≤2s 出字、说「打开记事本」≤5s 出窗 ×10） | 要真人发声、真麦克风、真模型 Key |
| 打字窗说 3 句 ≤2s 上屏、回车发出 3/3 | 要真人说话 |
| 音量条读数与丢话提示观感 | 要真人说话（日志侧 C5 可代跑） |
| 5 种手势真机各 5 次（落点/手感/拖动快慢） | `--execute` 真动鼠标，要真人在旁 |
| 执行中动键鼠 100ms 停手、指针归还、不卡键 | 同上 |
| 未接动作真机 refused（小球提示「还没接上」） | 真执行要 --execute + 真模型 |
| 标注层画/擦 5/5、点击穿透、截屏无标注、空闲 60s CPU | 要真模型发 annotate + 肉眼 |
| 偏好「以后都用简体」3 句生效、2000 字裁剪实效 | 要真模型多轮 |
| 100 次任务内存/线程回基线 | 要真模型连跑 |
| 三家真服务切换与超时/400 真网行为（F1/F4） | 要真 Key、真网络、花钱授权 |
| 30 分钟 daemon 全链路观感（小球/托盘/不闪） | 要真人看 |

## 报告格式（`AI代测报告.md`）

```markdown
# HandEye AI 代测报告（v2）
- 机器：Windows 版本 / 架构 / 是否交互桌面
- 仓库提交：<git rev-parse --short HEAD>（应 ≥ ca51163）
- 时间：YYYY-MM-DD HH:MM
- 构建：release 退出码=? size_mb=?（A3 ≤1.0MB？）

| 编号 | 项目 | 结论 | 实际证据 |
|---|---|---|---|
| A1 | 环境自检 | PASS/FAIL/BLOCKED | ... |
| B1..B13 | 自检命令 | ... | ... |
| C1..C7 | daemon | ... | ... |
| D1..D2 | 29 动作 dry-run/单测 | ... | ... |
| F1..F4 | 模型链 | ... | ... |
| G1..G3 | 崩溃/脱敏 | ... | ... |
| H1..H3 | 回归/稳定 | ... | ... |

## 待用户本人测（U 清单）
- ...

## 未做/做不了的
- ...（写清缺什么）
```

结论只写 `PASS` / `FAIL` / `BLOCKED`；`FAIL` 必须附原始输出与复现命令；`BLOCKED` 写明缺什么（缺 Key / 缺交互桌面 / 要真人 / 要 `--execute`）。
