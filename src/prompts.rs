//! prompts.rs — 提示词分场景、可编辑（T-036）。
//!
//! 提示词不再是一个大字符串：`<root>/prompts/` 下按场景分开，启动时读盘；
//! 缺了的文件按内置默认补写（`ensure`），改坏的文件报出文件名与第几行并退回内置默认（`load`），
//! 不会因此崩掉。文本里 `//` 开头的行只是说明，不发给模型；`{{名字}} … {{/名字}}` 是条件片段，
//! 只在对应情形才带上（`Case`）。
//!
//! 四个场景：
//! * `system.txt`   主任务（根据用户的话和窗口快照输出动作步骤）
//! * `relook.txt`   二次看（做完一步后画面和预期不一样时的复核）
//! * `annotate.txt` 标注（在截图上圈出要点的控件或区域）
//! * `notes.txt`    记忆（从用户原话里提炼长期偏好）
//!
//! 用户长期偏好（记忆）只进 `{{memory}}` 段里的 `{preferences}` 占位，别处不出现。

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// 场景文件所在目录（相对用户目录 `<root>`）。
pub const DIR: &str = "prompts";

/// 条件片段的名字；`{{名字}}` 出现未知名字时按错误报行号。
pub const PARTS: [&str; 8] = [
    "small_image",
    "relook",
    "precise",
    "has_marks",
    "streaming",
    "memory",
    "chinese",
    "english",
];

/// 四个场景及内置默认（与仓库 `defaults/prompts/` 逐字一致，有测试盯着）。
pub const SCENES: [(&str, &str); 4] = [
    ("system.txt", include_str!("../defaults/prompts/system.txt")),
    ("relook.txt", include_str!("../defaults/prompts/relook.txt")),
    ("annotate.txt", include_str!("../defaults/prompts/annotate.txt")),
    ("notes.txt", include_str!("../defaults/prompts/notes.txt")),
];

/// 某个场景的内置默认原文（带 `//` 说明）。
pub fn default_text(name: &str) -> Option<&'static str> {
    SCENES.iter().find(|(n, _)| *n == name).map(|(_, t)| *t)
}

/// 这一次拼提示词时的情形：哪些条件片段该带上。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Case {
    /// 截图偏小。
    pub small_image: bool,
    /// 做完一步会复核（二次看）。
    pub relook: bool,
    /// 精确模式：每步都要核对。
    pub precise: bool,
    /// 屏幕上已有程序画的编号圈。
    pub has_marks: bool,
    /// 模型在流式输出（边收边做）。
    pub streaming: bool,
    /// 用户读英文（不写中文）。默认 false = 中文。
    pub english: bool,
    /// 用户长期偏好；空串表示没有记忆，`{{memory}}` 整段不带。
    pub memory: String,
}

/// 片段名是否该带上。
fn switch(name: &str, c: &Case) -> bool {
    match name {
        "small_image" => c.small_image,
        "relook" => c.relook,
        "precise" => c.precise,
        "has_marks" => c.has_marks,
        "streaming" => c.streaming,
        "memory" => !c.memory.trim().is_empty(),
        "chinese" => !c.english,
        "english" => c.english,
        _ => false,
    }
}

/// 去掉 `//` 说明行与多余空行后的正文（行号校验仍在原文上做）。
fn plain(text: &str) -> String {
    let mut out = String::new();
    for l in text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim_start().starts_with("//"))
    {
        if !l.is_empty() || !(out.is_empty() || out.ends_with("\n\n")) {
            out.push_str(l);
            out.push('\n');
        }
    }
    out.trim_end().to_string()
}

/// 单独一行上的 `{{name}}` 或 `{{/name}}`：名字，以及是不是结束标记。
fn marker(line: &str) -> Option<(&str, bool)> {
    let name = line.trim().strip_prefix("{{")?.strip_suffix("}}")?.trim();
    Some(name.strip_prefix('/').map_or((name, false), |n| (n.trim(), true)))
}

/// 文本本身对不对：标记得是认识的、得成对；`{preferences}` 只能写在 `{{memory}}` 段里。
/// 错误信息带文件名和行号；内容为空（全是注释）也报在 `:1`。
pub fn check_text(file: &str, text: &str) -> Result<(), String> {
    let mut open: Option<(&str, usize)> = None;
    let mut body = 0usize;
    for (i, l) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let n = i + 1;
        if l.trim_start().starts_with("//") {
            continue;
        }
        if !l.trim().is_empty() {
            body += 1;
        }
        if l.contains("{preferences}") && open.map(|(o, _)| o) != Some("memory") {
            return Err(format!(
                "{file}:{n}：{{preferences}} 只能写在 {{{{memory}}}} 段里"
            ));
        }
        match (marker(l), open) {
            (None, _) => {}
            (Some((name, _)), _) if !PARTS.contains(&name) => {
                return Err(format!(
                    "{file}:{n}：未知标记 {{{{{name}}}}}，可用：{}",
                    PARTS.join("、")
                ));
            }
            (Some((name, false)), None) => open = Some((name, n)),
            (Some((name, false)), Some((o, at))) => {
                return Err(format!(
                    "{file}:{n}：{{{{{name}}}}} 之前缺少 {{{{/{o}}}}}（第 {at} 行开始）"
                ));
            }
            (Some((name, true)), Some((o, _))) if o == name => open = None,
            (Some((name, true)), _) => {
                return Err(format!("{file}:{n}：{{{{/{name}}}}} 没有对应的 {{{{{name}}}}}"));
            }
        }
    }
    match open {
        Some((name, at)) => Err(format!("{file}:{at}：{{{{{name}}}}} 缺少 {{{{/{name}}}}}")),
        None if body == 0 => Err(format!("{file}:1：没有内容（// 开头的是注释），先用内置默认")),
        None => Ok(()),
    }
}

/// 按 `Case` 挑出该带的片段，并把 `{preferences}` 换成用户记忆；顺手压掉空行。
fn pick(text: &str, c: &Case) -> String {
    let mut out = String::new();
    let mut hidden = false;
    for l in text.lines() {
        match marker(l) {
            Some((_, true)) => hidden = false,
            Some((name, false)) => hidden = !switch(name, c),
            None if !hidden => {
                let line = if l.contains("{preferences}") {
                    l.replace("{preferences}", c.memory.trim())
                } else {
                    l.to_string()
                };
                out.push_str(&line);
                out.push('\n');
            }
            None => {}
        }
    }
    let mut clean: Vec<&str> = Vec::new();
    for l in out.lines() {
        if l.trim().is_empty() {
            if clean.is_empty() || clean.last().is_some_and(|p| p.trim().is_empty()) {
                continue;
            }
            clean.push("");
        } else {
            clean.push(l);
        }
    }
    while clean.last().is_some_and(|l| l.trim().is_empty()) {
        clean.pop();
    }
    clean.join("\n")
}

/// 读回来、校验过的各场景正文（已去注释）。渲染时再按 `Case` 挑片段。
#[derive(Clone, Debug, Default)]
pub struct Prompts {
    scenes: BTreeMap<String, String>,
}

impl Prompts {
    /// 渲染某个场景；场景名不认识或渲染后为空时返回空串。
    pub fn render(&self, scene: &str, c: &Case) -> String {
        self.scenes
            .get(scene)
            .map(|t| pick(t, c))
            .unwrap_or_default()
    }

    /// 主任务提示词（老接口 `load_prompt` 走这里）。
    pub fn main(&self, c: &Case) -> String {
        self.render("system.txt", c)
    }
}

/// 一次读盘的结果：生效的提示词、发现并退回默认的问题（报文件名与行号）、补写了哪些文件。
#[derive(Clone, Debug, Default)]
pub struct Loaded {
    pub prompts: Prompts,
    pub issues: Vec<String>,
    pub created: Vec<String>,
}

/// 缺哪个场景文件就用内置默认补写哪个；已存在的文件不碰。返回补写了哪些。
pub fn ensure(root: &Path) -> Vec<String> {
    let mut made = Vec::new();
    for (name, text) in SCENES {
        let path = root.join(DIR).join(name);
        if path.exists() {
            continue;
        }
        if let Some(parent) = path.parent() {
            if fs::create_dir_all(parent).is_err() {
                continue;
            }
        }
        if fs::write(&path, text.replace("\r\n", "\n").as_bytes()).is_ok() {
            made.push(format!("已创建 {DIR}/{name}"));
        }
    }
    made
}

/// 启动读盘：先补缺失的文件，再逐个校验；坏的报出文件名与行号，该场景先用内置默认。
pub fn load(root: &Path) -> Loaded {
    let created = ensure(root);
    let mut issues = Vec::new();
    let mut scenes = BTreeMap::new();
    for (name, default) in SCENES {
        let rel = format!("{DIR}/{name}");
        let path = root.join(DIR).join(name);
        let fallback = || plain(&default.replace("\r\n", "\n"));
        let Ok(bytes) = fs::read(&path) else {
            issues.push(format!("{rel}：读不到文件，先用内置默认"));
            scenes.insert(name.to_string(), fallback());
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            issues.push(format!("{rel}：不是 UTF-8 编码，先用内置默认"));
            scenes.insert(name.to_string(), fallback());
            continue;
        };
        let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        match check_text(&rel, &text) {
            Ok(()) => {
                scenes.insert(name.to_string(), plain(&text));
            }
            Err(e) => {
                issues.push(format!("{e}"));
                scenes.insert(name.to_string(), fallback());
            }
        }
    }
    Loaded {
        prompts: Prompts { scenes },
        issues,
        created,
    }
}

/// 只取主任务提示词（默认情形：中文、无记忆、无附件条件）。
pub fn load_main(root: &Path) -> (String, Vec<String>) {
    let l = load(root);
    (l.prompts.main(&Case::default()), l.issues)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "handeye_prompts_{}_{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read(root: &Path, name: &str) -> String {
        fs::read_to_string(root.join(DIR).join(name)).unwrap()
    }

    fn default_render(name: &str, c: &Case) -> String {
        pick(&plain(&default_text(name).unwrap().replace("\r\n", "\n")), c)
    }

    fn all_case() -> Case {
        Case {
            small_image: true,
            relook: true,
            precise: true,
            has_marks: true,
            streaming: true,
            english: false,
            memory: "用户喜欢深色主题".into(),
        }
    }

    /// 验收 1：分场景文件全读盘，删 3 个文件各 1 次均自动补写。
    #[test]
    fn all_scenes_read_from_disk_and_three_deleted_files_come_back_3_of_3() {
        let root = tmp("read");
        let first = load(&root);
        assert_eq!(first.created.len(), 4, "{:?}", first.created);
        assert!(first.issues.is_empty(), "{:?}", first.issues);
        for (name, text) in SCENES {
            assert!(root.join(DIR).join(name).is_file(), "{name}");
            assert_eq!(
                first.prompts.render(name, &Case::default()),
                default_render(name, &Case::default()),
                "{name} 默认渲染"
            );
            let _ = text;
        }
        let mut ok = 0;
        for name in ["relook.txt", "annotate.txt", "notes.txt"] {
            fs::remove_file(root.join(DIR).join(name)).unwrap();
            let again = load(&root);
            assert!(
                again.created.iter().any(|c| c.contains(name)),
                "删 {name} 后应补写：{:?}",
                again.created
            );
            assert!(again.issues.is_empty(), "{:?}", again.issues);
            assert_eq!(
                read(&root, name),
                default_text(name).unwrap().replace("\r\n", "\n"),
                "{name} 补写内容应与内置默认一致"
            );
            ok += 1;
        }
        assert_eq!(ok, 3, "删 3 个文件各补写一次");
        let _ = fs::remove_dir_all(&root);
    }

    /// 验收 2：改一行重启即生效 3/3；改坏报行号并退回默认 3/3，不崩。
    #[test]
    fn edit_one_line_applies_and_broken_file_reports_line_3_of_3_each() {
        let root = tmp("edit");
        load(&root);
        let edits: [(&str, &str); 3] = [
            ("system.txt", "这句是改过的主提示词 EDIT_SYS。"),
            ("relook.txt", "这句是改过的复核提示词 EDIT_RELOOK。"),
            ("notes.txt", "这句是改过的记忆提示词 EDIT_NOTES。"),
        ];
        let mut applied = 0;
        for (name, line) in edits {
            let mut text = read(&root, name);
            text.push_str(line);
            text.push('\n');
            fs::write(root.join(DIR).join(name), &text).unwrap();
            let l = load(&root);
            assert!(l.issues.is_empty(), "{name}：{:?}", l.issues);
            assert!(
                l.prompts.render(name, &Case::default()).contains(line),
                "{name} 改一行应生效"
            );
            applied += 1;
        }
        assert_eq!(applied, 3, "改一行生效 3/3");

        let broken: [(&str, &str, &str); 3] = [
            ("system.txt", "第一行\n{{nope}}\n", ":2"),
            ("relook.txt", "开头\n{{small_image}}\n没关\n", ":2"),
            ("notes.txt", "{preferences}\n", ":1"),
        ];
        let mut handled = 0;
        for (name, bad, want_line) in broken {
            fs::write(root.join(DIR).join(name), bad).unwrap();
            let l = load(&root);
            let hit = l
                .issues
                .iter()
                .find(|i| i.contains(name))
                .unwrap_or_else(|| panic!("{name} 改坏应报出来：{:?}", l.issues));
            assert!(hit.contains(want_line), "{name} 报行号：{hit}");
            assert_eq!(
                l.prompts.render(name, &Case::default()),
                default_render(name, &Case::default()),
                "{name} 改坏应退回内置默认"
            );
            let l2 = load(&root);
            assert!(l2.issues.iter().any(|i| i.contains(name)));
            handled += 1;
        }
        assert_eq!(handled, 3, "改坏报行号并退回默认 3/3");
        let _ = fs::remove_dir_all(&root);
    }

    /// 验收 3：7 种条件片段只在对应场景出现，14/14 正确。
    #[test]
    fn seven_condition_fragments_only_where_they_belong_14_of_14() {
        let root = tmp("parts");
        let l = load(&root);
        let p = &l.prompts;
        let d = Case::default();
        let mut n = 0;
        let mut hit = |cond: bool, what: &str| {
            assert!(cond, "{what}");
            n += 1;
        };

        let mut c = d.clone();
        c.small_image = true;
        hit(p.render("system.txt", &c).contains("截图尺寸偏小"), "small_image 开");
        hit(!p.main(&d).contains("截图尺寸偏小"), "small_image 关");

        let mut c = d.clone();
        c.relook = true;
        hit(p.render("system.txt", &c).contains("再拍一张图来问你"), "relook 开");
        hit(!p.main(&d).contains("再拍一张图来问你"), "relook 关");

        let mut c = d.clone();
        c.precise = true;
        hit(p.render("system.txt", &c).contains("精确模式"), "precise 开");
        hit(!p.main(&d).contains("精确模式"), "precise 关");

        let mut c = d.clone();
        c.has_marks = true;
        hit(p.render("annotate.txt", &c).contains("已有的编号圈"), "has_marks 开");
        hit(!p.render("annotate.txt", &d).contains("已有的编号圈"), "has_marks 关");

        let mut c = d.clone();
        c.streaming = true;
        hit(p.render("system.txt", &c).contains("正在流式输出"), "streaming 开");
        hit(!p.main(&d).contains("正在流式输出"), "streaming 关");

        let mut c = d.clone();
        c.memory = "用户喜欢深色主题".into();
        hit(p.render("system.txt", &c).contains("关于这位用户的长期偏好"), "memory 开");
        hit(!p.main(&d).contains("关于这位用户的长期偏好"), "memory 关");

        let mut c = d.clone();
        c.english = true;
        hit(
            p.render("system.txt", &c).contains("用英文回答")
                && !p.render("system.txt", &c).contains("用中文回答"),
            "english",
        );
        hit(
            p.main(&d).contains("用中文回答") && !p.main(&d).contains("用英文回答"),
            "chinese",
        );
        assert_eq!(n, 14, "7 种片段各 2 次判定");

        // 不串场：relook.txt 没有 precise 的句子，notes.txt 不出现截图相关的话
        let a = all_case();
        assert!(!p.render("relook.txt", &a).contains("先核对控件名"));
        assert!(!p.render("notes.txt", &a).contains("截图"));
        assert!(!p.render("annotate.txt", &a).contains("正在流式输出"));
        // 渲染结果不留标记、不留注释、不出连续三段空行
        for (name, _) in SCENES {
            let t = p.render(name, &a);
            assert!(
                !t.contains("{{") && !t.contains("}}") && !t.contains("//") && !t.contains("\n\n\n"),
                "{name}: {t}"
            );
            assert!(!t.contains("{preferences}"), "{name} 占位应已替换");
        }
        assert!(!p.main(&d).contains("{preferences}"), "无记忆时占位不应残留");
        let _ = fs::remove_dir_all(&root);
    }

    /// 验收 4（沿用 settings 里的老测试 + 这里多盯一眼）：内置默认与仓库 defaults 逐字一致。
    #[test]
    fn repo_defaults_match_builtin_1_of_1() {
        let norm = |s: &str| s.replace("\r\n", "\n");
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("defaults")
            .join("prompts");
        let mut all = true;
        for (name, text) in SCENES {
            let repo = fs::read_to_string(dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            all &= norm(&repo) == norm(text);
            assert_eq!(norm(&repo), norm(text), "{name} 与内置默认不一致");
        }
        assert!(all);
    }

    /// 验收 5：提示词内明文凭证命中 0；用户记忆只进记忆段。
    #[test]
    fn no_plaintext_credentials_and_memory_only_in_memory_block_1_of_1() {
        let root = tmp("secret");
        let l = load(&root);
        let a = all_case();
        let mut hits = 0;
        for (name, text) in SCENES {
            hits += crate::scan_text_for_credentials(&text.replace("\r\n", "\n"));
            hits += crate::scan_text_for_credentials(&l.prompts.render(name, &a));
            hits += crate::scan_text_for_credentials(&l.prompts.render(name, &Case::default()));
        }
        assert_eq!(hits, 0, "提示词里不应出现明文凭证");

        let sentinel = "偏好哨兵：界面一律用深色";
        let mut c = a.clone();
        c.memory = sentinel.to_string();
        let main = l.prompts.main(&c);
        assert_eq!(main.matches(sentinel).count(), 1, "记忆只出现一次");
        let at = main.find(sentinel).unwrap();
        assert!(
            main[..at].contains("关于这位用户的长期偏好"),
            "记忆应紧跟在记忆段的说明之后"
        );
        assert!(main.ends_with(sentinel), "记忆段是最后一段，后面不再有别的");
        for name in ["relook.txt", "annotate.txt", "notes.txt"] {
            assert!(
                !l.prompts.render(name, &c).contains(sentinel),
                "{name} 不应带上用户记忆"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }
}
