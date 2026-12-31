# HandEye — 开工入口约定（第一入口）

> 任何改动前先读本文件与 `RULES.md`、`HandEye-完整计划与验收标准.md`，再连看板读第一屏。
> 本文件不依赖看板即可读到，是启动链第一环；与服务器 ops 看板 `handeye` 的 AGENTS.md/RULES.md 同效。

## 项目说明
学 SayHand 做法自研（不 fork、不复用其代码）：Rust + windows-rs + WebView2，Windows 语音桌面控制。结构化控件树与截图并行取证 + 确定性门控（100% 确定免截图，否则立即拉图）+ 极轻量且功能优先。

## 主要参考项目（只学做法，不复用代码）
- 参考项目：**SayHand**（学它的做法自研，不 fork、不复用其代码；源码位置待用户确认，不许猜）。
- **写我们任何功能模块前，必须先读透 SayHand 的对应模块**（步骤、状态机、边界处理、坑），再动笔写我们的；没读透不写。
- 读完后把「学到了什么 / 我们怎么做」一句话讲给用户，再动手。


## 本会话专属红线（用户 2026-12-31 指定，必守）
1. **每做完一个阶段必须四路同步**：一个阶段（或任务）收口后，必须把同一状态同步到四处——① Git 源码仓（Gitee `lv06/handeye` 与 GitHub `24K06/handeye`，两边同一提交）② 项目云空间 `HandEye-源码/` ③ 服务器 ops 看板（状态 / 运行记录 / 交接）④ 项目自带待办看板；四处一致才算阶段完成，缺一处不算。（服务器源码目录 `/home/ubuntu/ai-handoff/src/handeye` 照旧随传）
2. **先读参考项目再动我们自己的**：每次读或写我们自己项目的代码/文档前，必须先读一遍参考项目 **SayHand** 对应模块源码，读透了再写；没读透不写。

## 源码位置
- 私有源码仓：https://gitee.com/lv06/handeye
- 发布仓：https://gitee.com/quartz-lab/B3（只放发布包与更新清单，不放源码与签名密钥；B1/B2 属其他项目）
- 项目共享云空间：根目录（计划/约定文档）、`HandEye-源码/`（源码副本）
- 服务器源码目录：`/home/ubuntu/ai-handoff/src/handeye`（官方自动巡检）
- 服务器 ops 看板：`http://43.143.81.7/ops/8MxWGoPFH7Byut08bwT2fMLQjrUkVGKh/mcp`，project 填英文代号 `handeye`
- 面板（用户验收用）：`http://43.143.81.7/ops/8MxWGoPFH7Byut08bwT2fMLQjrUkVGKh/panel`
> 凭证纪律：上述链接自带访问密钥，只发给信任的 AI，不进公开仓库、不进发布包、不回显到公开日志。签名起步采用本机自签（D-009，用户授权），正式签名密钥与发布授权待用户明确指令，未填先问、不猜。

## 开工顺序（先读，没读完不许动手）
1. `list_projects()` → 认项目代号 `handeye`
2. `read_status` → `read_agents` → `read_rules` → `read_decisions` → `read_handover` → `read_runs` → `read_src_changes` → `read_board` / `read_item` → `read_project_location` → `read_handover_readiness`
3. 源码位置未填先向用户拿真实地址、`set_project_location` 补上，绝不猜
4. 把关键红线极简复述给用户确认；改代码前先讲方案，用户点头再动手

## 开工后必做（缺一项不算完）
1. 改前带时间戳备份（`update_board` 置「进行中」先于动手）
2. `create_item(..., criteria=...)` 或 `set_acceptance_criteria` 写清「怎么算完成」
3. 每完成一小步 `report_progress`；`append_run` 记构建/打包/验签/失败结果
4. `append_handover` 记「做了什么 / 下一步第一件事 / 卡在哪 / 踩过的坑」
5. 有关键决定 `add_decision`，位置变化 `set_project_location`
6. **双看板状态同步**：服务器 ops 看板与项目自带待办看板的同一条目状态必须一致，改一处就同步改另一处，缺一不算完
7. **每次改完同步上传源码**（见 RULES.md 红线第 10 条），未同步不算改完
8. 核对 `STATUS.md` 已自动刷新；「待验收」须先有该条目 `append_run`，「已完成 / 封存」只由用户本人确认

## 状态口径
待办 / 进行中 / 待验收（AI 完工且流程跑完，只差用户实测）/ 已完成·封存（仅用户本人验收，AI 不得自判或回退）。

## 权威来源
- 完整计划与 84 条严格验收标准：`HandEye-完整计划与验收标准.md`（工程根目录与项目云空间根目录各一份；用户指定：云空间里有完整方案，按它做事）
- 进度/日志/交接/决定：服务器 ops 看板 `handeye`
- 任务与标准镜像：项目自带待办看板（3 父 + 12 子）
