# HandEye AI 代测手册（给在 Windows 上代测的 AI 看）

你的任务：在一台 Windows 10 2004+ / Windows 11 x64 的电脑上，按本手册逐条运行 HandEye 的自检与命令行实测，把**实际命令输出**整理成一份 `AI代测报告.md` 交给用户。目标是替用户跑掉不需要真人动手的那部分「本机待办」。

> **版本提示（2027-01-01，提交 `95f6c93`）**：首轮代测（提交 `51f9b90`）的 D4 在 release 版失败，根因是 `Cargo.toml` 的 `panic = "abort"` 使 `case_crash_fallback` 注入的 panic 无法被 `catch_unwind` 接住，进程直接 0xC0000409 退出。现已改为 `panic = "unwind"`，请重编 release 后重跑 D4 与 D7；其余 D1–D14、R1–R2 首轮已 PASS（真 Key 链路 DeepSeek 一家通过）。

## 0. 硬规矩（先读完再动手）

1. **只读验收，不改产品代码**：不要修改仓库里的源码/脚本/配置模板，不要 `git commit`、`git push`、不要发版、不要上传任何东西、不要动发布仓。
2. **不要用用户的真实数据目录**：所有会写文件的命令都用隔离目录。在 PowerShell 里先设环境变量，后续每个新开的 PowerShell 窗口都要重新设：
   ```powershell
   $env:HANDEYE_ROOT = "$env:TEMP\handeye-ai-test"
   ```
   `handeye` 的数据（`settings.toml`、`logs/`、`prompts/`、`secrets/` 等）全部落到这个目录；不要用仓库根目录当 `HANDEYE_ROOT`，也不要在仓库根目录直接跑 `handeye restore`（会覆盖用户改过的配置）。
3. **不要执行 `handeye run ... --execute`**，也不要运行任何会真的发送鼠标键盘事件的命令（`--execute` 会真操作桌面）。只做 dry-run（不带 `--execute`）。
4. **不要读/打印 Key**：不打印环境变量里的 Key，不打开用户 `secrets/`；只用 `handeye secret` 自己造一个测试值验证 DPAPI。
5. **不编造**：每条结论只写命令行**真实输出**或文件里**真实看到**的内容；条件不具备（没有交互桌面、没有签名证书、没有真麦克风、没有真模型 Key）就记 `BLOCKED` 并写清缺什么，不要猜 PASS。
6. 会花时间的测试（30 分钟 `watch`、正式 5 分钟×3 轮 `lightweight`）可以跑，但先告诉用户预计时长；不要静默等待几十分钟。
7. 报告文件写到仓库根目录的 `AI代测报告.md`（未跟踪文件，不要提交）。

## 1. 环境与构建

假设仓库在 `C:\handeye`（以实际路径为准），PowerShell 进到仓库根目录：

```powershell
Set-Location C:\handeye
$env:HANDEYE_ROOT = "$env:TEMP\handeye-ai-test"
Remove-Item -Recurse -Force $env:HANDEYE_ROOT -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $env:HANDEYE_ROOT | Out-Null

python scripts\check_env.py          # 空跑环境自检：Rust / VS2022 C++ 生成工具 / WebView2 / cmake，输出 JSON，failed 应为 0
cargo build --release                # 产出 target\release\handeye.exe
$exe = ".\target\release\handeye.exe"
```

- 记下 `check_env.py` 的 JSON 里 `passed/failed`；`cargo build --release` 的退出码与 `.exe` 字节数（应 ≤10MB，记 `size_mb`）。

## 2. 逐条测试

每条格式：**编号｜对应待办｜命令/操作｜判 PASS 的条件｜记什么**。命令前都先确认 `$env:HANDEYE_ROOT` 已设好（当前窗口）。

### D1 环境自检
- 命令：`python scripts\check_env.py`
- PASS：最后输出的 JSON `"failed": 0`。
- 记：`passed`、`failed` 数字与失败项名字。

### D2 发布前本地自检 `handeye check`
- 命令：`& $exe check`
- PASS：输出 `CHECK ok=6 fail=0 secret_hits=0`（`secret_hits` 必须为 0）。
- 记：整行输出。

### D3 日志自检 `--selftest`
- 命令：`& $exe --selftest`
- PASS：打印 `SELFTEST_OK rotations_present=true last_size=... exported=...`（没有 `SELFTEST_FAIL`）。
- 记：整行输出（`exported=` 与 `files=`）。

### D4 六类故障注入 `handeye suite`
- 命令：`& $exe suite`
- PASS：6 行 `SUITE_CASE <名字> ok`，最后 `SUITE total=6 passed=6 failed=0`。
- 记：`SUITE total=...` 行与是否有 `fail` 行。

### D5 提示词分场景（T-036 可代跑部分）
都在隔离的 `$env:HANDEYE_ROOT` 里做：
1. 先运行 `& $exe prompt`（会按内置默认补写 `prompts\` 下 4 个文件）→ 输出非空，且**不含** `{{`、`{{/`、`{preferences}` 这些未渲染标记；也不含以 `//` 开头的说明行。
   PASS：输出里有中文主提示语句、无残留标记。
2. 检查 `$env:HANDEYE_ROOT\prompts\` 下有 `system.txt`、`relook.txt`、`annotate.txt`、`notes.txt` 四个文件。
3. 删掉 `$env:HANDEYE_ROOT\prompts\relook.txt`，再跑 `& $exe prompt` → `relook.txt` 被自动补写回来（与 `defaults\prompts\relook.txt` 内容一致，忽略换行差异）。
4. 把 `$env:HANDEYE_ROOT\prompts\system.txt` 写坏：在文件末尾追加一行 `{{nope}}`，再跑 `& $exe prompt 2>&1` → stderr 出现 `PROMPT_WARN prompts/system.txt:<行号>`（或含 `system.txt:` 的行号提示），stdout 仍打印出可用的主提示词（退回内置默认），不崩溃、退出码 0，且**用户改坏的文件没有被覆盖**。
5. `& $exe restore` → 打印 `RESTORE file=...`；`prompts\` 下 4 个文件回到默认；`backups\restore_*\` 下留有被改坏文件的备份。
- PASS：1–5 全满足。记：每步关键输出行、`PROMPT_WARN` 原文。

### D6 运行日志与私密文本（T-037 可代跑部分）
1. 在 `$env:HANDEYE_ROOT` 写一个 `mock.sse`（**UTF-8 不带 BOM**，块之间空一行）：
   ```
   data: {"choices":[{"delta":{"content":"{\"kind\":\"click\",\"target\":{\"name\":\"确定\"}}"}}]}

   data: {"choices":[{"delta":{"content":"{\"kind\":\"type\",\"target\":{\"name\":\"搜索框\"},\"text\":\"你好世界\"}}"}}]}

   data: [DONE]
   ```
   （可以用 python 写：`python -c "import pathlib,os; ..."`，或用记事本存为 UTF-8 无 BOM。）
2. 跑 dry-run：`& $exe run "打开记事本" --mock "$env:HANDEYE_ROOT\mock.sse"`
   PASS：打印若干 `ACTION ...` 行（不碰键鼠），退出码 0。
3. 看 `$env:HANDEYE_ROOT\logs\`：
   - 有至少一个 `run-*.jsonl`；每行是 JSON，含 `"at"`、`"t"`、`"level"`、`"module"`、`"event"`、`"msg"` 六个键。
   - 默认 `[log] text` 未开时：日志里语音/打字只出现字数（如 `"chars":7`、`"chars":12`），**不出现** `打开记事本`、`你好世界` 原文（`Select-String` 查不到）。
   - `system.log`、`operation.log`、`ai.log` 照常存在。
4. 打开原文开关：在 `$env:HANDEYE_ROOT\settings.toml` 的 `[log]` 段加/改 `text = true`（没有就新建该段），重跑第 2 步，再看新的 `run-*.jsonl`：
   PASS：出现 `打开记事本` 与 `你好世界` 原文；且日志里仍然没有明文 key（`secret_hits` 见 D2 / `scripts\diagnostics.py`）。
5. 凭证扫描：`python scripts\diagnostics.py` → 输出 `REGISTERED=... COVERAGE=100.0% SECRET_HITS=0 SCANNED_FILES=...`。
- PASS：3、4、5 全满足。记：`run-*.jsonl` 文件名、任选一行的前 200 字符、开关前后 `chars` 对比、两行 `diagnostics.py` 输出。

### D7 崩溃记录 `crashes.jsonl`（T-037 可代跑部分）
- 命令：`& $exe suite`（里面的 `crash_fallback` 会在 `%TEMP%\handeye_fault_crash_<pid>\logs\crashes.jsonl` 注入一次崩溃）
- 查找：
  ```powershell
  Get-ChildItem $env:TEMP -Directory -Filter "handeye_fault_crash_*" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
  ```
  读该目录下 `logs\crashes.jsonl`。
- PASS：文件存在且每行是 JSON，含 `"at"`、`"version"`（`"0.0.1 build=1"`）、`"thread"`、`"place"`、`"what"`；文件里不含中文（语音/屏幕原文不落盘）。
- 记：最新目录名、`crashes.jsonl` 行数、第一行内容。

### D8 DPAPI 密钥存取（T-035 可代跑部分）
隔离 `$env:HANDEYE_ROOT` 下：
```powershell
"test-value-123" | & $exe secret set demo
& $exe secret status
Select-String -Path "$env:HANDEYE_ROOT\secrets\demo.dpapi" -Pattern "test-value-123" -ErrorAction SilentlyContinue
& $exe secret remove demo
& $exe secret status
```
- PASS：`SECRET_SAVED name=demo ...`；`SECRET_STORED count=1 names=demo`；`demo.dpapi` 存在且**搜不到明文** `test-value-123`；`SECRET_REMOVED name=demo`；最后 `SECRET_STORED count=0`。
- 记：每步输出行与 `Select-String` 是否有匹配（应为无）。

### D9 空闲事件循环
- 命令：`& $exe idle --seconds 5`
- PASS：`IDLE_DONE seconds=5`，退出码 0；`$env:HANDEYE_ROOT\logs\` 下出现新的 `run-*.jsonl` 且含 `idle start` 记录。
- 记：输出行与日志行。

### D10 连续抓屏自测 `handeye watch`
- 短跑：`& $exe watch --idle 3 --seconds 5 --fps 30`
- PASS：输出一行 `WATCH idle_s=3 idle_frames=0 active_s=5 fps_target=30 frames=<约150> rate=<27~33> ... dxgi/gdi ... after_stop_frames=<等于 frames>`。
  - 判：`idle_frames=0`；`rate` 在 27.0–33.0；`after_stop_frames` 等于 `frames`（停下不再涨）；`lost=0`。
- 长跑（可选，30 分钟，Q2 条目 1）：`& $exe watch --idle 0 --seconds 1800 --fps 30`，跑前跑后各记一次 `(Get-Process handeye).WorkingSet64`，算增量是否 ≤5%；再 10 分钟记 `Get-Process handeye | Select-Object Id,Handles,WorkingSet64` 与 `WATCH` 行里的 `frames`（`held` 帧逻辑由单测覆盖）。
- 记：WATCH 整行；长跑的前后内存数字（MB）。

### D11 单实例与设置热重启（T-034 可代跑部分）
隔离 `$env:HANDEYE_ROOT` 下：
1. 启动：`Start-Process -FilePath $exe -ArgumentList "ui"`（窗口会显示约 20 秒后自己退出；先跑一次让 `settings.toml` 生成/存在）。
2. 立刻再开第二个：`& $exe ui`
   PASS：屏幕出现 `UI_ALREADY_RUNNING woken=true`（第二个实例唤醒第一个后退出），`(Get-Process handeye).Count` 为 1。
   （注意第一个 `handeye ui` 输出在它自己的窗口里；若要抓它的输出，用 `Start-Process -RedirectStandardOutput ...`。）
3. 热重启：在第一个 `handeye ui` 还活着的 20 秒内，往 `$env:HANDEYE_ROOT\settings.toml` 末尾追加一行注释（例如 `# ai-test`）保存；等 3–5 秒；查 `$env:HANDEYE_ROOT\logs\system.log`（及 `run-*.jsonl`）应有 `worker restart reason=settings gen=` 1 条、随后 `worker start gen=` 1 条。
   PASS：3 秒内出现 `worker restart reason=settings`，且界面进程没有退出/重启（进程 Id 不变）。
- 记：`UI_ALREADY_RUNNING` 行、进程计数、日志里的 `worker restart` 行。

### D12 发布干跑（T-015 可代跑部分）
- 命令：`python scripts\publish.py --dry-run`
- PASS：退出码 0，输出里“发布动作数 = 0”，没有上传、没有创建/修改发布条目。
- 若报缺本机签名证书/需要 `setup_signing.ps1`：记 `BLOCKED`（本机没备签名证书，不是产品缺陷），**不要**自行生成证书或 `--publish`。
- 记：输出末尾摘要。

### D13 轻量实测（T-013 可代跑，耗时）
- 试跑（约 3–5 分钟）：`python scripts\lightweight.py --exe target\release\handeye.exe --idle-wait 30`
- 正式（默认空闲 300 秒 ×3 轮，约 15–20 分钟）：`python scripts\lightweight.py --exe target\release\handeye.exe`
- PASS：脚本输出判定全 PASS，并生成/更新 `scripts\轻量实测报告.md`（含 3 次原始记录与均值、阈值判定）。
- 记：均值三行（空闲常驻内存、任务峰值、空闲 CPU）与判定结果；报告路径。
- 跑之前先告知用户预计时长。

### D14 全量单测（含交互桌面项）
- 命令：`cargo test -- --test-threads=1`
- PASS：全部通过（`test result: ok`，无 failed）。
- 说明：`snapshot::tests::real_limits_take_effect_on_live_tree` 与 `snapshot::tests::real_window_snapshot_has_tree_frame_and_consistent_identity` 需要**交互式桌面会话**；没有桌面（无头/服务会话）时这两条可能失败，此时记 `BLOCKED（无交互桌面，2 条 snapshot::real_* 未过）`，其余测试结果照记。
- 记：`test result:` 行（passed/failed/ignored），以及失败用例名字。

## 3. 这些不要做，直接记 BLOCKED（要真人或要条件）

| 范围 | 原因 |
|---|---|
| 真麦克风说话（T-022 / T-023 / T-024 语音相关） | 要真人说话、真实底噪、USB 拔插；且 `voice.rs` 采集还没接进主流程 |
| 真听写/模型服务（T-020/T-025/T-026/T-030/T-032） | 要用户给真 Key 与真网络、会花钱；没授权不要用 |
| 真鼠标键盘动作（T-031/T-033 及任何 `--execute`） | 会真点真打用户桌面；要真人在旁看着 |
| 管理员窗口 UIPI（T-033/T-035） | 要以管理员身份开目标窗口，跨权限验证要人配合 |
| 截图/托盘/悬浮球/设置窗/标注层（T-021/T-024/T-034 界面部分） | 要肉眼/截图判断外观、点击托盘菜单；且设置窗/标注层/打字窗多数还没接主流程 |
| 发布与更新（T-014/T-015 真发） | 未经用户明确说「发布」一律不做 |
| 系统代理/注册表（T-027/T-025 注册表 Key） | 改系统代理/读用户 Key 有风险，交本人 |
| T-019 `Pages`、T-032 `relook` 真帧、T-033 `gesture` 进 29 动作、T-034 真工作线程接 `ThreadWorker` | 当前主流程还没接入，测不了；标 `BLOCKED（未接入主流程）` |

## 4. 报告格式（`AI代测报告.md`）

```markdown
# HandEye AI 代测报告
- 机器：Windows 版本 / 架构 / 是否交互桌面（是/否）
- 仓库提交：<git rev-parse --short HEAD>
- 时间：YYYY-MM-DD HH:MM
- 环境自检：passed=? failed=?
- 构建：cargo build --release 退出码=? size_mb=?

| 编号 | 项目 | 结论 | 实际证据（命令输出关键行 / 文件路径） |
|---|---|---|---|
| D1 | 环境自检 | PASS / FAIL / BLOCKED | ... |
| D2 | handeye check | PASS | `CHECK ok=6 fail=0 secret_hits=0` |
...

## 未做/做不了的
- ...
```

结论只写 `PASS` / `FAIL` / `BLOCKED` 三种；`FAIL` 必须附上原始输出与复现命令；`BLOCKED` 必须写缺什么（缺 Key/缺交互桌面/未接入/要真人）。
