//! D2 的行级语法片段：剥注释、认容器、取边的端点。
//!
//! **为什么不各写一份**：`palette` / `formatter` / `scope` / `outline` / `lint` 看的是同一份正文，
//! 各抄一段"剥注释 + 认容器 + 块字符串"的代码，加语法变体时必然漂。D2 这一层刻意**没有 AST**
//! （与 lint 里其它文本格式同一策略：行式扫描、可预测、不会因为一个语法变体整页空白），
//! 于是共享这一小层的收益最大。真正的语法错交给 D2 的 wasm 编译器报（它带行列号）。
//!
//! ⚠️ **块字符串收尾语义以随包编译器实测为准，不是"收尾 | 与开块缩进对齐"**
//! （审计 2026-12-07 CC-2 曾按后者推断，被实测证伪）。实证：D2 v0.1.34（`client2/tools/d2`），
//! 探针 `var/audit-2026-12-07/fix-clientd2/semantics*.cjs`：
//! - 收尾 fence 在**任何缩进**都收块（`close_col2/col4`、容器内更深/更浅收尾均编译通过）；
//! - fence 是开块时 `|` 的连续串（`|` / `||` / `|||`…），块内出现**同一 fence** 即收块，
//!   与缩进无关，甚至行中出现也收（`midline_pipe_single` 实测报错）；
//! - 正文含竖线（markdown 表格的孤立 `|` 行）必须用更长 fence（`x: ||md … ||`），
//!   此时孤立 `|` 行**不**收块（`fence_table` 实测通过）；单 `|` fence 下孤立 `|` 行就是收尾，
//!   D2 自己也这么收（`lone_pipe_col0_mid` 实测报错）—— 我们的扫描器必须与编译器一致，
//!   不能假装单 fence 下的孤立 `|` 行合法。**别再按"缩进对齐"直觉改回去。**
//!
//! ⚠️ 剥注释必须**认引号**：D2 里 `style.fill: "#f00"` 是常规写法，
//! 按"见到 `#` 就截断"处理会把 `#f00` 前面的引号留下，于是每份带颜色的文档都报一次
//! 「引号没有闭合」—— 假报警会把问题面板变成噪音。
//!
//! ⚠️ 切分必须**认引号**：D2 的 id 允许引号内含任意字符（`"a:b"` / `"a->b"` / `"a -- b"`），
//! 裸 `split_once(':')` / 逐字节找箭头会把引号里的 `:` / `->` 当语法，造出假节点假边并写坏文档
//! （审计 2026-12-07 CC-8）。节点行、连接符、边端点统一走 [`first_unquoted`] 这一套引号状态。

/// D2 的保留字：它们开的块是**属性块**（`classes: { … }`），不是图里的容器。
/// `outline` 不把它们当容器、`scope` 不把它们当作用域。
pub(crate) const KEYWORDS: [&str; 9] = [
    "classes", "vars", "layers", "scenarios", "steps", "style", "direction", "title", "label",
];

pub(crate) fn is_keyword(name: &str) -> bool {
    KEYWORDS.contains(&name)
}

/// 去掉行内的 `#` 注释；引号内的 `#` 是正文（颜色值），不能当注释起点。
pub(crate) fn strip_comment(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_quote = false;
    let mut escaped = false;
    for c in line.chars() {
        if escaped {
            out.push(c);
            escaped = false;
            continue;
        }
        match c {
            '\\' if in_quote => {
                out.push(c);
                escaped = true;
            }
            '"' => {
                in_quote = !in_quote;
                out.push(c);
            }
            '#' if !in_quote => break,
            _ => out.push(c),
        }
    }
    out
}

/* ---------------- 块字符串（`x: |md … |` / `x: ||md … ||`） ---------------- */

/// 一行在块字符串状态机里的身份。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum BlockLine {
    /// 普通结构行：照常解析。
    Structure,
    /// 这一行**开**了一个块字符串（`x: |md`）。本行的 `|md` 之后全是内容，
    /// 但 `x:` 这部分仍然是结构（它声明了节点 `x`）—— 需要的话用 [`block_string_decl`] 取。
    Open,
    /// 块字符串的内容行（**含收尾 fence 的那一行**）：不参与任何结构解析。
    Content,
}

/// D2 块字符串的行级状态机：喂一行原文，告诉你这行是结构还是内容。
///
/// **为什么在这里而不在各调用方**：`palette` / `formatter` / `lint` / `outline` / `scope`
/// 看的是同一份正文，各写各的行扫描必然漂。同一份合法的 `|md … |` 文档曾经：
/// 配色把 markdown 正文逐行当节点**写回源码**（图直接编译不过），校验报「花括号没有闭合」，
/// 大纲把散文和收尾的 `|` 列成节点（审计 2026-11-03 H-11 / L-32）。
/// 五处共用这一个状态机，加语法变体时才不会漂。
///
/// **收尾规则以随包 D2 编译器为准**（审计 2026-12-07 CC-1 / CC-2，实测）：
/// 收尾 fence 出现在**任何缩进**都收块（不是"与开块缩进对齐"），fence 之前的文本仍是内容。
/// 正文里要写竖线（markdown 表格的孤立 `|` 行等）必须换更长的 fence（`x: ||md … ||`）——
/// 单 `|` fence 下孤立 `|` 行就是收尾，D2 自己也这么收。
#[derive(Debug, Default)]
pub(crate) struct BlockStrings {
    /// 当前块字符串的收尾 fence（开块时 `|` 的连续串）；None = 不在块里。
    fence: Option<String>,
}

impl BlockStrings {
    pub(crate) fn new() -> Self {
        Self { fence: None }
    }

    /// 当前是不是正处在一个块字符串里（还没见到收尾 fence）。
    pub(crate) fn in_block(&self) -> bool {
        self.fence.is_some()
    }

    /// 喂一行**原文**（不要先剥注释：块内 `#` 是正文；开块行的注释判定由这里统一做）。
    pub(crate) fn step(&mut self, raw: &str) -> BlockLine {
        if let Some(fence) = &self.fence {
            // 收尾 fence 之前的文本仍是内容；同一行 fence 之后的部分属于结构，
            // 行级扫描无法表达，交给 D2 编译器报（它带行列号）。
            if raw.contains(fence.as_str()) {
                self.fence = None;
            }
            return BlockLine::Content;
        }
        let head = strip_comment(raw);
        if let Some(fence) = block_string_fence(head.trim()) {
            self.fence = Some(fence);
            return BlockLine::Open;
        }
        BlockLine::Structure
    }
}

/// 这一行是不是在开一个块字符串：`x: |md` / `x: |code java` / `x: ||md` / `x: |`
///（fence 必须在**值**的位置）。生产路径走 [`BlockStrings::step`]（它还要记住 fence），
/// 这个布尔判定只给测试用。
///
/// `head` 要是剥过注释、trim 过的文本。`a: 用 | 分隔` 不算 —— fence 前面不是 `:`。
#[cfg(test)]
pub(crate) fn opens_block_string(head: &str) -> bool {
    block_string_fence(head).is_some()
}

/// 开块行的收尾 fence（`|` 的连续串）：`x: ||md` → `Some("||")`；不是开块行 → None。
fn block_string_fence(head: &str) -> Option<String> {
    // 第一个引号外的 `|`：`x: "a|b"` 里的竖线在引号里，不是 fence
    let pos = first_unquoted(head, '|')?;
    if !head[..pos].trim_end().ends_with(':') {
        return None;
    }
    // fence = `|` 的连续串（`||` 用于正文本身含竖线的场景，D2 官方写法）
    let rest = &head[pos..];
    let fence_len = rest.chars().take_while(|&c| c == '|').count();
    let tail = &rest[fence_len..];
    // 语言标记按空白分词，每词全 ASCII 字母数字：`|md` / `|code java`；空 tail 也允许（`x: |`）
    if !tail.split_whitespace().all(|w| w.chars().all(|c| c.is_ascii_alphanumeric())) {
        return None;
    }
    Some("|".repeat(fence_len))
}

/// 开块那一行的**声明部分**：`x: |md` → `x:`（已剥注释）。
///
/// 块字符串的值从下一行才开始，所以这一行的 `|md` 不是标签。拿整行去做结构解析的话，
/// `outline` 会列出一个名叫 `|md` 的节点、`palette` 会把标签当成 `"|md"`
/// （审计 2026-11-03 L-32）。
pub(crate) fn block_string_decl(raw: &str) -> String {
    let head = strip_comment(raw);
    match first_unquoted(&head, '|') {
        Some(pos) => head[..pos].trim_end().to_string(),
        None => head.trim_end().to_string(),
    }
}

/// 第一个不在引号里的 `target` 的字节偏移（认 `\"` 转义）。
pub(crate) fn first_unquoted(s: &str, target: char) -> Option<usize> {
    let mut in_quote = false;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quote = false;
            }
            continue;
        }
        if c == '"' {
            in_quote = true;
        } else if c == target {
            return Some(i);
        }
    }
    None
}

/// 只剥**一对**外层引号：`""a""` → `"a"`（不是 `a`）。
///
/// `trim_matches('"')` 会剥掉所有外层引号，写回路径就与真节点对不上
/// （审计 2026-12-07 CC-9）。
pub(crate) fn strip_one_quote_pair(s: &str) -> &str {
    match s.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner) => inner,
        None => s,
    }
}

/// 这一行是不是"开了一个块"：`名: {`（或裸 `{`）。返回容器名；裸块返回 `"(匿名)"`。
///
/// 一行内既开又关（`名: { a -> b }`）不算 —— 那种行不改变缩进层级。
pub(crate) fn container_name(text: &str) -> Option<String> {
    if !text.ends_with('{') {
        return None;
    }
    let head = text.trim_end_matches('{').trim().trim_end_matches(':').trim();
    let name = head.trim_matches('"').trim();
    if name.is_empty() {
        return Some("(匿名)".to_string());
    }
    if name.contains(char::is_whitespace) {
        // `footnote: 说明 {` 之类：取最后一个词之外的部分都不可靠，宁可当普通行
        return Some(name.to_string());
    }
    Some(name.to_string())
}

/// 这一行里有连接符（`->` / `<-` / `<->` / `--`）。
///
/// **引号内的箭头是 id 的一部分**（`"a->b": x`），不是连接符（审计 2026-12-07 CC-8）。
pub(crate) fn is_edge(text: &str) -> bool {
    let mut in_quote = false;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quote = false;
            }
            continue;
        }
        match c {
            '"' => in_quote = true,
            '-' | '<' => {
                let rest = &text[i..];
                if rest.starts_with("->") || rest.starts_with("<-") || rest.starts_with("--") {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// 边的两端（链式 `a -> b -> c` 会给出三个）。
///
/// 标签（`a -> b: 说明`）先切掉（**第一个引号外的冒号**），避免把标签里的 `-` 当连接符；
/// 引号内的箭头 / 冒号是 id 的一部分，不参与切分（审计 2026-12-07 CC-8）。
pub(crate) fn edge_endpoints(text: &str) -> Vec<String> {
    // 没有连接符就不是边：`a: 标签` 这种行切完标签只剩裸 `a`，会吐出一个假端点。
    if !is_edge(text) {
        return Vec::new();
    }
    let body = match first_unquoted(text, ':') {
        Some(pos) => &text[..pos],
        None => text,
    };
    split_connection(body)
        .into_iter()
        .map(|s| strip_one_quote_pair(s.trim()).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 按连接符切分，保留每一段原文（含引号）。引号内的 `->` / `--` 不算连接符。
/// 与 `palette::split_d2_connection` 同一套引号状态，供大纲取端点用。
fn split_connection(text: &str) -> Vec<&str> {
    const OPS: [&str; 4] = ["<->", "->", "<-", "--"];
    let mut segs = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_quote = false;
    let mut escaped = false;
    while i < text.len() {
        let c = text[i..].chars().next().unwrap();
        if in_quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quote = false;
            }
            i += c.len_utf8();
            continue;
        }
        if c == '"' {
            in_quote = true;
            i += 1;
            continue;
        }
        if let Some(op) = OPS.iter().find(|op| text[i..].starts_with(**op)) {
            segs.push(&text[start..i]);
            i += op.len();
            start = i;
            continue;
        }
        i += c.len_utf8();
    }
    segs.push(&text[start..]);
    segs
}

/* ---------------- 写入方向：转义与健壮的名字 ---------------- */

/// D2 的保留字：写成裸字会被当成属性键，不是节点名。
pub(crate) const RESERVED: &[&str] = &[
    "direction", "shape", "style", "label", "icon", "near", "tooltip", "link", "class", "classes",
    "vars", "title", "layers", "scenarios", "steps", "constraint", "width", "height",
    "source-arrowhead", "target-arrowhead",
];

/// D2 字符串字面量：**一律加引号**。
///
/// 标签里出现 `#`（D2 的注释符）、`{`、`;`、`->` 时裸写都会被解析成别的东西，
/// 引号是唯一处处安全的写法（`style.fill` 的颜色值同理）。
pub(crate) fn d2_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 一个名字在 D2 里能不能裸写；不能就加引号。
///
/// D2 的 `.` 是路径分隔符，而 Mermaid 的 id 允许 `.`（`a.b` 裸写会被当成「容器 a 里的 b」）；
/// 保留字、带空格与标点的 id 同理。中文裸写是合法的（`前端应用` 不需要引号）。
pub(crate) fn d2_id(id: &str) -> String {
    let bare = !id.is_empty()
        && id.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !RESERVED.contains(&id);
    if bare { id.to_string() } else { d2_str(id) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_stripping_respects_quotes() {
        // 颜色值里的 `#` 不是注释
        // 颜色值 `"#f00"` 里的 `"#` 会提前终止 `r#"…"#`，故用 `r##"…"##`
        assert_eq!(strip_comment(r##"a.style.fill: "#f00" # 真的注释"##).trim(), r##"a.style.fill: "#f00""##);
        assert_eq!(strip_comment("x -> y: 说明").trim(), "x -> y: 说明");
        assert_eq!(strip_comment(r#"a: "含 \" 引号""#).trim(), r#"a: "含 \" 引号""#);
    }

    #[test]
    fn container_name_reads_the_head_before_the_brace() {
        assert_eq!(container_name("集成层: {"), Some("集成层".to_string()));
        assert_eq!(container_name("组{"), Some("组".to_string()));
        assert_eq!(container_name("{"), Some("(匿名)".to_string()));
        // 一行既开又关：不改变层级
        assert_eq!(container_name("组: { a -> b }"), None);
        assert_eq!(container_name("a -> b"), None);
    }

    #[test]
    fn edge_endpoints_handle_chains_arrows_and_labels() {
        assert_eq!(edge_endpoints("a -> b: 标签"), vec!["a", "b"]);
        assert_eq!(edge_endpoints("a -> b -> c"), vec!["a", "b", "c"]);
        assert_eq!(edge_endpoints("a <-> b"), vec!["a", "b"]);
        assert_eq!(edge_endpoints("a -- b"), vec!["a", "b"]);
        assert_eq!(edge_endpoints("a: 标签"), Vec::<String>::new());
    }

    #[test]
    fn ids_are_quoted_only_when_needed() {
        assert_eq!(d2_id("网关"), "网关");
        assert_eq!(d2_id("user_1"), "user_1");
        assert_eq!(d2_id("shape"), "\"shape\"", "保留字要加引号");
        assert_eq!(d2_id("a.b"), "\"a.b\"", "点号是路径分隔符，不能裸写");
        assert_eq!(d2_id("两 个词"), "\"两 个词\"");
        assert_eq!(d2_str("行1\n行2"), "\"行1\\n行2\"");
        assert_eq!(d2_str(r#"含 " 引号"#), r#""含 \" 引号""#);
    }

    /// 审计 CC-1：语言标记按空白分词（`|code java`），空 tail 也允许。
    #[test]
    fn block_string_language_tags_allow_spaces() {
        assert!(opens_block_string("x: |md"));
        assert!(opens_block_string("x: |code java"));
        assert!(opens_block_string("x: |latex"));
        assert!(opens_block_string("x: |"));
        assert!(opens_block_string("x: ||md"));
        // fence 必须在值的位置；引号里的竖线不是 fence
        assert!(!opens_block_string("a: 用 | 分隔"));
        assert!(!opens_block_string(r#"x: "a|b""#));
        // 标记里有非字母数字的词不算（`|code java!`）
        assert!(!opens_block_string("x: |code java!"));
    }

    /// 审计 CC-2：收尾按 fence，与缩进无关；|| fence 下孤立 | 不收块。
    /// 语义实证见文件头注释（D2 v0.1.34 + semantics*.cjs）。
    #[test]
    fn block_string_closes_on_fence_at_any_indent() {
        // 单 | fence：收尾 | 无论缩进都收块
        for close in ["|", "  |", "    |"] {
            let mut b = BlockStrings::new();
            assert_eq!(b.step("x: |md"), BlockLine::Open);
            assert_eq!(b.step("  hi"), BlockLine::Content);
            assert_eq!(b.step(close), BlockLine::Content);
            assert!(!b.in_block(), "收尾 {close:?} 应收块");
            assert_eq!(b.step("y: 2"), BlockLine::Structure);
        }
        // 单 | fence：内容里的孤立 | 行就是收尾（与 D2 编译器一致，不假装它合法）
        let mut b = BlockStrings::new();
        b.step("x: |md");
        b.step("| a | b |"); // 行中出现 | 即收块
        assert!(!b.in_block());
        // || fence：孤立 | 行不收块，收尾是 ||
        let mut b = BlockStrings::new();
        assert_eq!(b.step("x: ||md"), BlockLine::Open);
        assert_eq!(b.step("| a | b |"), BlockLine::Content);
        assert_eq!(b.step("|"), BlockLine::Content);
        assert!(b.in_block(), "|| fence 下孤立 | 不该收块");
        assert_eq!(b.step("| c | d |"), BlockLine::Content);
        assert_eq!(b.step("||"), BlockLine::Content);
        assert!(!b.in_block());
        assert_eq!(b.step("y: 2"), BlockLine::Structure);
    }

    /// 审计 CC-8：引号内的冒号 / 箭头不是语法。
    #[test]
    fn quoted_ids_are_not_split_on_colon_or_arrow() {
        assert_eq!(first_unquoted(r#""a:b": x"#, ':'), Some(5));
        assert_eq!(first_unquoted(r#""a->b": x"#, ':'), Some(6));
        assert!(!is_edge(r#""a->b": x"#));
        assert!(!is_edge(r#""a -- b""#));
        assert!(is_edge(r#"q -> "a:b""#));
        assert_eq!(edge_endpoints(r#"q -> "a:b""#), vec!["q", "a:b"]);
        assert_eq!(edge_endpoints(r#"q -- "a -- b""#), vec!["q", "a -- b"]);
        // 转义引号不提前结束引号状态
        assert_eq!(first_unquoted(r#""a\"b": x"#, ':'), Some(6));
    }

    /// 审计 CC-9：只剥一对外层引号。
    #[test]
    fn strip_one_quote_pair_keeps_inner_quotes() {
        assert_eq!(strip_one_quote_pair(r#""a""#), "a");
        assert_eq!(strip_one_quote_pair(r#"""a"""#), r#""a""#);
        assert_eq!(strip_one_quote_pair("a"), "a");
        assert_eq!(strip_one_quote_pair(r#""a"#), r#""a"#);
    }
}

