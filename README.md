# HandEye

Windows 桌面语音控制：说一句（按住说话或唤醒词），程序看当前窗口与屏幕、让模型给出下一步动作、门控确认后由执行器动手；随时可用「停止」或 Esc 打断。

- 当前版本：**0.0.1**（内部号 1），版本号见 `version.json`
- 语言/技术栈：Rust（windows-rs）+ 单 exe；设置窗用 WebView2
- 许可：专有；随包第三方依赖与许可文本见 `THIRD_PARTY_LICENSES.md`

## 功能（当前可用）

| 块 | 说明 |
|---|---|
| 听觉 | `handeye daemon` 常驻主循环：按住热键开麦→本地门限→听写→短语秒判/Agent→小球，松手即关麦；可配快捷键、组合键说话、持续聆听＋唤醒词；中英停止/确认/改口词识别；听写走 OpenAI 兼容接口，失败退避重试 |
| 看 | 前台窗口 UIA 控件树（限深度/节点、单次 ≤100ms）＋屏幕截图，两路同一时间戳对齐 |
| 想 | OpenAI 兼容视觉＋工具调用模型，流式取步；单步 JSON 一闭合即用，不等整段流结束 |
| 动手 | 29 个动作全部过路由表：旧 8 个 UIA 走确定性优先路径，双击/右键/拖动/滚动/长按走手势时序（落点 ≤2px），未接动作 refused + 人话不静默；点击/输入/滚动双核对（控件与画面都在才动手）；指针租借、用户接管即让路；高危动作先确认；Esc 直停 |
| 兜底 | 六类故障注入用例（麦克风丢失、窗口切换、显示器变化、模型超时、按键卡住、崩溃）全部有记录、有回退 |
| 设置 | 顶部小球五态＋托盘；设置窗（WebView2）按需打开、关窗即释放；打字窗（语音上屏 + 回车发出）、音量条与丢话提示、每任务六段耗时（laps）、按需开的标注层（画/擦、点击穿透、截屏无标注、内容跟踪） |
| 轻量与隐私 | 空闲不轮询、截图只在内存；Key 用 DPAPI 按账号加密，日志只记长度不记内容（开 `[log] text` 才记原文），日志轮转 3 份/64KB，运行日志按 run 落 JSONL（16MB 换卷、按龄与总量清理），崩溃写 `logs/crashes.jsonl`（封顶 1MB），使用记录 7 天自动删 |
| 更新 | 设置窗「检查更新」→ 提示 → 下载 → 校验 SHA-256 与签名身份 → 安装重启 |

## 下载与安装

发布仓：`https://gitee.com/quartz-lab/B3`（只放发布包与更新清单，不放源码）。

1. 进发布仓的 Releases，下载最新一版 `handeye-v<版本>.exe`（唯一附件，正式签名）。
2. 双击运行即可；首次运行会生成 `settings.toml` 与日志目录。
3. 更新清单可直读：`https://gitee.com/quartz-lab/B3/raw/master/update.json`。

> 老用户升级：打开设置窗点「检查更新」，有新版时会出现「下载并安装」。程序会等自己退出后覆盖并重启。

## 构建（本机）

按 `环境清单.md` 备齐工具链（Rust stable、VS2022 C++ 生成工具、WebView2 Runtime）。

```powershell
cargo build --release                                    # 出包 target\release\handeye.exe
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup_signing.ps1     # 首次：生成本机自签证书
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\sign_release.ps1      # 正式签名包 → dist\handeye-v<版本>.exe
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify_signature.ps1 -File dist\handeye-v0.0.1.exe
```

CI：`.github/workflows/ci.yml`（windows-latest）跑离线单测、参考性全量单测、release 构建、包体积 ≤10MB 检查、轻量接口自检。

## 发布（必须用户明确说「发布」）

```powershell
python scripts\publish.py --dry-run                # 干跑：只做本地构建/验签与步骤预演，不上传
python scripts\publish.py --publish --notes "本次更新要点"   # 真发：构建→验签→单包上传→写清单→回读→下载比对→签名核对
```

顺序固定：正式签名构建 → 验签 → 单包上传（一个发布条目只挂一个包）→ 更新清单写入 → 清单回读 → 下载 SHA 比对 → 签名一致性核对。
未加 `--publish` 时一律不发，发布动作数 = 0。

## 目录

```
src/            主程序（agent/wire/snapshot/executor/gate/... 见各文件头注释）
assets/         设置窗内置页面
scripts/        version.py / backup.py / sign_release.ps1 / verify_signature.ps1 / diagnostics.py / lightweight.py / publish.py
docs 等         RULES.md（红线） AGENTS.md（约定与位置） 离线测试报告.md 更新清单规范.md 环境清单.md 设置说明.md PRIVACY.md 接线台账.md 验收核对.md 本机实测清单.md AI代测手册.md（v2 全量版）
defaults/       默认设置与默认提示词模板（与内置默认逐字一致）
version.json    显示版、内部号、历史号
```

## 已知限制

- 真机桌面两条测试（`snapshot::tests::real_*`）需要交互式桌面，CI 上会失败或跳过，等本机实测。
- 轻量实测需本机跑 `python scripts/lightweight.py --exe target\release\handeye.exe` 出具 3 次采样报告。
- 模型与听写服务需用户自己在 `settings.toml` 填兼容地址；Key 走环境变量或 `handeye secret set`。
