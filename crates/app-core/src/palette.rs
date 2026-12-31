//! 自动配色的**色系注册表**与**确定性落地**。
//!
//! 为什么色值不由模型给：同一个提示词两次生成，模型给的 hex 每次不同；它还看不见当前
//! 主题，暗色下常写出刺眼的浅底。跨格式更是各写一套（Mermaid `classDef` / DOT
//! `fillcolor` / D2 `style.fill`）。所以这里的约定是：
//!
//!   * **模型只写角色**（`:::lvl-entry` / `palette_role="ext"` / `X.class: decide`），
//!     语义判断是它擅长的，色值不是；
//!   * **色系 = 一个种子色相 + 一条明度/饱和度梯度**，七个角色按固定色相偏移派生。
//!     于是"加一个色系"是在 [`SEEDS`] 里加一行，而不是手抄 36 个 hex；
//!   * **颜色还编码结构**：没有语义特征的节点按它所在的 `subgraph` / `cluster` /
//!     D2 容器分子组上色（色相轮，最多 9 档）。七个角色只覆盖"入口/判断/数据/外部/
//!     异常"这些**语义**，而真实架构图里的绝大多数节点是普通节点 —— 只按角色上色会
//!     出现"一大片同色"，分组才是它们真正的区分维度。
//!   * 落地是**纯函数**（正文进、正文出，不读会话），可以在单测里钉死，也可以被
//!     前端在任何时刻重跑（换色系 = 重新展开，0 次模型调用）。
//!
//! 五个格式的落地方式（文本格式的颜色能被 `convert` 认，换格式时跟着走）：
//!
//! | 格式 | 怎么写 | 为什么这么写 |
//! |---|---|---|
//! | Mermaid | 文档末尾追加 `classDef lvl-* …` + `class A,B lvl-*`（分组再追加 `style <subgraphId>`） | classDef 是 Mermaid 唯一不给节点加噪音的批量上色方式；`style` 是唯一能给**框**上色的方式 |
//! | DOT | 文档末尾追加 `A [fillcolor=…, color=…, fontcolor=…]` | DOT 允许后出现的语句覆盖属性，不必改原文 |
//! | D2 | 文档末尾追加 `A.style.fill: …` | D2 的属性后写者生效；不碰用户已有的 `classes:` 块 |
//! | drawio | 每个 cell 的 `style` 里写 `fillColor/strokeColor/fontColor` + `dgmPalette/dgmOrig*` | 未知 style 键 drawio 导出会保留；原色与色系跟着文件走，不需要应用侧影子状态 |
//! | Excalidraw | element 的 `strokeColor/backgroundColor` + `customData.dgmPalette/dgmOriginal` | element 是唯一的颜色载体；`customData` 随场景 JSON 保存 |
//!
//! 生成的内容一律用注释包在 `dgm-palette:begin/end` 之间 —— 重跑就是替换这一块，
//! **幂等**，且用户看得见"哪些行是程序加的"。
//!
//! 已知边界（如实写下来，不假装支持）：
//!   * 画布型（drawio / Excalidraw）按元素形状/标签上色；原色与色系存在
//!     drawio 的自定义 style 键 / Excalidraw 的 `customData` 里，支持换色与清除；
//!   * Mermaid 只有 flowchart 能这么上色（序列图/状态图/类图没有 classDef）；
//!   * 色值落进文档后**不跟随主题** —— 换主题要重新点一次配色；
//!   * "已有颜色"只认**真的带颜色**的 `classDef`（或 `style`）：用户把 `classDef` 删了、
//!     节点上的 `:::catalog` 还在，不该被当成"已经有色"而整批跳过。

use app_ipc::{
    FormatId, PaletteApplyRes, PaletteInfo, PaletteLine, PaletteMode, PaletteNode, PaletteProbe,
    PaletteRole, PaletteScan, RoleSwatch,
};
use std::collections::BTreeMap;

use crate::convert;

/* ------------------------------------------------------------------ 注册表 */

/// 六个图表角色。顺序即"从主干到边角"，也是提示词里讲解的顺序。
///
/// 名字会以 `lvl-` 前缀写进文档（`lvl-main`）：既短，又不会跟用户自己的 class 撞。
pub const ROLES: [&str; 7] = ["main", "entry", "decide", "data", "ext", "risk", "note"];

/// 角色类名的前缀。`lvl-main` / `lvl-entry` …
pub const ROLE_PREFIX: &str = "lvl-";

/// 一个色系的种子：色相 + 基础饱和度。**明度不在这里** —— 明度来自统一的梯度，
/// 这样才能保证任何色系在任何角色上都落在同一档对比度上。
struct Seed {
    id: &'static str,
    zh: &'static str,
    en: &'static str,
    hue: f32,
    sat: f32,
}

/// 可选色系。加一种 = 加一行（前端菜单、`app_info`、提示词三处自动跟上）。
///
/// 色相不是随便填的：七个角色里六个有色相，**任意两个必须相隔 >= [`MIN_SEP_HUE`]**，
/// 告警还固定在 [`RISK_HUE`]（暖红）—— 所以梯度会自己挑方向（见 [`ladder`]）。
/// 加色系时先跑 `every_palette_keeps_its_roles_apart`，别靠肉眼选。
///
/// **为什么是 6 个而不是 8 个**（2026-10-30 实测，CIE76）：
/// 角色铺满 210° 色相，每个色系自带一条彩虹，于是两个色系挨得近时"换色系等于没换"——
/// 8 个色系里 青瓷(192°) / 藕紫(258°) 的**同角色**最小 ΔE 只有 2。
/// 去掉 青瓷(192°) 与 靛青(238°) 之后，同角色跨色系的最差 ΔE 是 17、中位 26。
/// 想再加色系？先量"同角色跨色系最小 ΔE >= 15"，别只看主色。
///
/// `tungsten`（钨灰）是特例：饱和度接近 0，角色靠**明度阶梯**分开（打印/线框风）。
const SEEDS: [Seed; 6] = [
    Seed { id: "indigo", zh: "黛蓝", en: "Indigo", hue: 210.0, sat: 0.40 },
    Seed { id: "pine", zh: "松绿", en: "Pine", hue: 168.0, sat: 0.42 },
    Seed { id: "lotus", zh: "藕紫", en: "Lotus", hue: 258.0, sat: 0.34 },
    Seed { id: "olive", zh: "橄榄", en: "Olive", hue: 95.0, sat: 0.40 },
    Seed { id: "ochre", zh: "赭石", en: "Ochre", hue: 42.0, sat: 0.48 },
    Seed { id: "tungsten", zh: "钨灰", en: "Tungsten", hue: 218.0, sat: 0.05 },
];

/// 告警角色的固定色相（与 UI 的 `--err` 同族，跨主题/跨色系都这么红）。
const RISK_HUE: f32 = 6.0;

fn find(id: &str) -> Option<&'static Seed> {
    SEEDS.iter().find(|s| s.id == id)
}

/// 这个 id 是不是合法色系（对外只暴露布尔，`Seed` 不外泄）。
pub fn is_known(id: &str) -> bool {
    find(id).is_some()
}

/// 全部色系 id（设置校验、菜单顺序都吃这一份）。
pub fn ids() -> Vec<&'static str> {
    SEEDS.iter().map(|s| s.id).collect()
}

/// 文档里的角色类名：`lvl-<role>`。
pub fn role_class(role: &str) -> String {
    format!("{ROLE_PREFIX}{role}")
}

/// 反解：`lvl-decide` → `decide`；不是我们的类返回 `None`。
pub fn role_of_class(class: &str) -> Option<&'static str> {
    let tail = class.strip_prefix(ROLE_PREFIX)?;
    ROLES.iter().copied().find(|r| *r == tail)
}

/// 给 `app_info` 的完整清单（亮/暗两套色值都给，前端画色块用）。
pub fn infos() -> Vec<PaletteInfo> {
    SEEDS
        .iter()
        .map(|s| PaletteInfo {
            id: s.id.to_string(),
            name_zh: s.zh.to_string(),
            name_en: s.en.to_string(),
            roles: ROLES
                .iter()
                .map(|r| {
                    let (lf, ls, lt) = swatch(s, r, false);
                    let (df, ds, dt) = swatch(s, r, true);
                    PaletteRole {
                        role: (*r).to_string(),
                        light: RoleSwatch { fill: lf, stroke: ls, text: lt },
                        dark: RoleSwatch { fill: df, stroke: ds, text: dt },
                    }
                })
                .collect(),
            edge_light: edge_swatch(s, false),
            edge_dark: edge_swatch(s, true),
        })
        .collect()
}

/// 色系的中文名（提示词、状态栏、菜单共用）。
pub fn name_zh(id: &str) -> Option<&'static str> {
    find(id).map(|s| s.zh)
}

/// 色系的英文名（英文界面）。
pub fn name_en(id: &str) -> Option<&'static str> {
    find(id).map(|s| s.en)
}

/// 提示词里的配色约定：**模型只写角色，不写色值**。
///
/// 画布型返回 `None`（那边没有角色机制，写进去也没人兑现）。三种文本格式各给一行
/// 可照抄的例子 —— 真实语料证明"给例子"比"讲规则"有效得多。
pub fn prompt_rules(format: FormatId) -> Option<&'static str> {
    match format {
        FormatId::Mermaid => Some(
            "配色由应用按色系落地，你**只标角色、绝不写色值**（不要写 style / classDef / #hex）：\n             - 入口/触发/终止：`A([开始]):::lvl-entry`\n             - 判断/分支：`C{是否通过?}:::lvl-decide`\n             - 数据/存储：`D[(用户库)]:::lvl-data`\n             - 外部系统/异步：`E[外部网关]:::lvl-ext`\n             - 异常/告警：`F[支付失败]:::lvl-risk`\n             - 说明/注释：`G[说明]:::lvl-note`\n             - 其余主链路节点什么都不加（默认 lvl-main）。",
        ),
        FormatId::Dot => Some(
            "配色由应用按色系落地，你**只标角色、绝不写色值**（不要写 fillcolor / color / fontcolor）：\n             在节点属性里写 `palette_role`：`A [shape=ellipse, palette_role=\"entry\"]`。\n             角色取值：main / entry / decide / data / ext / risk / note（其余节点不写即默认 main）。",
        ),
        FormatId::D2 => Some(
            "配色由应用按色系落地，你**只标角色、绝不写色值**（不要写 style.fill / stroke）：\n             用类名标注：`A.class: lvl-entry`（可写多行，分别给不同节点）。\n             角色取值：main / entry / decide / data / ext / risk / note（其余节点不写即默认 main）。",
        ),
        // PlantUML 第一版不做角色配色（skinparam 是全局样式，不是逐节点角色机制）
        FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => None,
    }
}

/* ------------------------------------------------------------------ 颜色数学 */

fn hue_norm(h: f32) -> f32 {
    ((h % 360.0) + 360.0) % 360.0
}

fn hue_dist(a: f32, b: f32) -> f32 {
    let d = (hue_norm(a) - hue_norm(b)).abs();
    if d > 180.0 {
        360.0 - d
    } else {
        d
    }
}

/// 非中性色系里任意两个角色色相的最小间隔（度）。
///
/// 低于它就分不清"这是异常还是主链路"。测试与 `ladder()` 共用同一个数 ——
/// 门禁和实现漂开的话，加色系时会出现"测试绿了、图上却糊成一片"。
pub const MIN_SEP_HUE: f32 = 32.0;

/// 一套色系**实际用到**的色相（顺序与 [`ROLES`] 一一对应）。
///
/// 规则（确定性，无随机）：
/// 1. 主干四个角色从种子上按 `35°` 步长展开；
/// 2. 方向由"离告警红最远的那个方向"决定 —— 正向会撞红就整体镜像，
///    于是暖色系（藕紫）也不用挪种子；
/// 3. `ext` 不在固定偏移上，而是从候选里挑第一个"谁也不挨着"的槽位
///    （`seed-45` 在暖色系里正好落在红带上）；
/// 4. `note` 与 `main` 同色相：它靠 6% 的低饱和变成近中性，区分它的是饱和度。
fn ladder(seed: &Seed) -> [f32; 7] {
    if seed.sat < NEUTRAL_SAT {
        // 中性色系：色相不参与区分（见 swatch 的明度阶梯特例）
        return [seed.hue; 7];
    }
    let along = |k: f32| seed.hue + k * HUE_STEP;
    let fwd = [along(0.0), along(1.0), along(2.0), along(3.0)];
    let mirrored = [along(0.0), along(-1.0), along(-2.0), along(-3.0)];
    let clearance = |l: &[f32; 4]| l.iter().map(|h| hue_dist(*h, RISK_HUE)).fold(f32::MAX, f32::min);
    let base = if clearance(&fwd) >= MIN_SEP_HUE { fwd } else { mirrored };

    let mut used: Vec<f32> = base.to_vec();
    used.push(RISK_HUE);
    let ext = [along(-45.0 / HUE_STEP), along(4.0), along(5.0), along(6.0)]
        .into_iter()
        .find(|h| used.iter().all(|u| hue_dist(*h, *u) >= MIN_SEP_HUE))
        .unwrap_or(along(4.0));
    [base[0], base[1], base[2], base[3], ext, RISK_HUE, seed.hue]
}

/// 色相展开的步长（度）。四个主干角色各占一格。
const HUE_STEP: f32 = 35.0;

/// 低于这个饱和度的色系按"中性"处理（角色靠明度分，不靠色相）。
const NEUTRAL_SAT: f32 = 0.12;

/// 中性色系里各角色的描边明度（顺序同 [`ROLES`]）。亮色一套、暗色一套：
/// 灰阶没有色相可用，只能靠明度台阶把七个角色拉开，且步长必须肉眼可分。
const GRAY_STROKE_LIGHT: [f32; 7] = [0.44, 0.32, 0.22, 0.58, 0.70, 0.50, 0.82];
const GRAY_STROKE_DARK: [f32; 7] = [0.62, 0.54, 0.46, 0.71, 0.80, 0.50, 0.88];

fn role_sat(seed_sat: f32, role: &str) -> f32 {
    match role {
        "risk" => seed_sat.max(0.58),
        // 说明类压到近中性：它不该抢主链路的注意力
        "note" => 0.06,
        _ => seed_sat,
    }
}

/// 连线的颜色：同一个色系的种子色相，但**压低饱和、暗一档**。
///
/// 线的职责是"结构"，不该跟角色抢注意力 —— 所以只用主色相的一点点倾向，
/// 而不是按源节点的角色染色（那需要按边序号写 `linkStyle`，文档一改就错位）。
fn edge_swatch(seed: &Seed, dark: bool) -> String {
    // 中性色系（钨灰）也给一条近乎无彩的线，保持"线框风"一致
    let s = (seed.sat * 0.45).min(0.30);
    hsl_hex(seed.hue, s, if dark { 0.66 } else { 0.40 })
}

/// 分组色相：按"首次出现顺序"编号的组依次旋转色轮。
///
/// `step` 取自组数（6 组以内保持 60°，组多了自动收窄），并避开固定的告警红 ——
/// 分组是**背景信息**，不能把"这里会出事"的红抢走。
fn group_hue(seed_hue: f32, idx: usize, groups: usize) -> f32 {
    // 色轮最多分 9 档（40° 一档）：22 个 subgraph 也照样能看出"不同块"，
    // 但不会出现 19 个 19° 间隔、肉眼分不开的色相。超出部分按顺序复用。
    let ring = groups.clamp(1, 9);
    let step = 360.0 / ring.max(6) as f32;
    let mut h = seed_hue + step * (idx % ring) as f32;
    let mut guard = 0;
    while hue_dist(h, RISK_HUE) < 26.0 && guard < 12 {
        h += 7.0; // 撞红就整体挪一点，确定性的
        guard += 1;
    }
    h
}

/// 槽位取色：`main/entry/…` 走角色槽位；`g0/g1/…` 走分组色轮。
///
/// 分组的填充比语义角色**再浅一档**：它表达"这是同一块"，不该和"这是异常/判断"抢注意力。
fn slot_swatch(seed: &Seed, slot: &str, dark: bool, groups: usize) -> (String, String, String) {
    let Some(idx) = slot.strip_prefix('g').and_then(|d| d.parse::<usize>().ok()) else {
        return swatch(seed, slot, dark);
    };
    let h = group_hue(seed.hue, idx, groups);
    let s = seed.sat;
    if dark {
        (hsl_hex(h, s * 0.52, 0.26), hsl_hex(h, s, 0.58), hsl_hex(h, s * 0.45, 0.90))
    } else {
        (hsl_hex(h, s * 0.52, 0.89), hsl_hex(h, s, 0.46), hsl_hex(h, s * 0.90, 0.22))
    }
}

/// 分组**框**的取色：和组内节点同色相，但明显更浅。
///
/// 框和节点用同一个填充色的话，节点会"溶"进背景里（实测 事件数据流：中间的
/// 数智中枢框 #dddfe9，里面的节点也是 #dddfe9，一眼看过去像几个白框）。
fn frame_swatch(seed: &Seed, idx: usize, groups: usize, dark: bool) -> (String, String, String) {
    let h = group_hue(seed.hue, idx, groups);
    let s = seed.sat;
    if dark {
        (hsl_hex(h, s * 0.40, 0.17), hsl_hex(h, s * 0.75, 0.45), hsl_hex(h, s * 0.40, 0.92))
    } else {
        (hsl_hex(h, s * 0.35, 0.955), hsl_hex(h, s * 0.75, 0.72), hsl_hex(h, s * 0.60, 0.28))
    }
}

/// 一个角色在某个主题下的 (fill, stroke, text)。
///
/// 明度梯度是全局的：亮色 94/50/22、暗色 22/60/90。于是"文字压在填充上"的对比度
/// 在每个色系、每个角色上都成立 —— 这是"自动"的另一半：不是挑好看的，是挑可读的。
fn swatch(seed: &Seed, role: &str, dark: bool) -> (String, String, String) {
    let hues = ladder(seed);
    let idx = ROLES.iter().position(|r| *r == role).unwrap_or(0);
    if seed.sat < NEUTRAL_SAT && role != "risk" {
        // 中性色系：填充恒为极浅/极深的一档，角色差异全在描边上（线框风）
        let l = if dark { GRAY_STROKE_DARK[idx] } else { GRAY_STROKE_LIGHT[idx] };
        let fill_l = if dark { 0.22 } else { 0.95 };
        return (
            hsl_hex(seed.hue, 0.04, fill_l),
            hsl_hex(seed.hue, 0.06, l),
            hsl_hex(seed.hue, 0.02, if dark { 0.90 } else { 0.20 }),
        );
    }
    // 告警永远是那一抹红：中性色系里它是**唯一**有色相的角色
    let h = if role == "risk" { RISK_HUE } else { hues[idx] };
    let s = role_sat(seed.sat, role);
    if dark {
        (hsl_hex(h, s * 0.55, 0.22), hsl_hex(h, s, 0.60), hsl_hex(h, s * 0.50, 0.90))
    } else {
        // 亮色填充曾经是 L94 / S×0.55：七个角色两两 ΔE 只有 1.2（人眼 ~2 以下看不出），
        // 节点身体几乎同色、全靠 1.6px 描边撑着。L88 / S×0.95 之后 ΔE 3.6–5.9，
        // 文字对比度仍有 7:1（可读性没牺牲）。
        (hsl_hex(h, s * 0.95, 0.88), hsl_hex(h, s, 0.50), hsl_hex(h, s * 0.95, 0.22))
    }
}

/// HSL → `#rrggbb`。不引第三方库：这里只需要"可预测"，不需要色彩管理。
fn hsl_hex(h: f32, s: f32, l: f32) -> String {
    let h = hue_norm(h) / 360.0;
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h * 6.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (h * 6.0).floor() as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let q = |v: f32| format!("{:02x}", (((v + m) * 255.0).round() as i32).clamp(0, 255));
    format!("#{}{}{}", q(r), q(g), q(b))
}

/* ------------------------------------------------------------------ 角色推断 */

/// 标签关键词 → 角色。确定性、可解释（用户看得懂为什么这个节点是红的）。
const RISK_WORDS: [&str; 8] = ["异常", "错误", "失败", "告警", "超时", "error", "fail", "alert"];
const ENTRY_WORDS: [&str; 8] = ["开始", "入口", "触发", "启动", "结束", "start", "begin", "end"];
// 「校验」不进这个词表：它同样出现在普通处理节点上（真实语料里"校验请求"多半是个方框），
// 拿它判断"是不是分支"会把主链路染成判断色。判断只认问号与明确的判断词。
const DECIDE_WORDS: [&str; 5] = ["是否", "判断", "?", "？", "if "];
const EXT_WORDS: [&str; 10] = [
    "外部", "第三方", "异步", "队列", "缓存", "网关", "external", "async", "queue", "cache",
];
/// 「数据/存储」：库表、持久化。与"外部系统"分开 —— 一类是你自己的数据，一类是别人的服务。
const DATA_WORDS: [&str; 8] = ["数据库", "库表", "存储", "归档", "database", "storage", "sql", "db"];

fn role_from_label(label: &str) -> Option<&'static str> {
    let l = label.to_lowercase();
    let hit = |words: &[&str]| words.iter().any(|w| l.contains(w));
    if hit(&RISK_WORDS) {
        return Some("risk");
    }
    if hit(&DECIDE_WORDS) {
        return Some("decide");
    }
    if hit(&DATA_WORDS) {
        return Some("data");
    }
    if hit(&EXT_WORDS) {
        return Some("ext");
    }
    if hit(&ENTRY_WORDS) {
        return Some("entry");
    }
    None
}

fn role_from_shape(shape: &str) -> Option<&'static str> {
    match shape {
        "diamond" | "hexagon" | "mdiamond" => Some("decide"),
        // 圆柱 / 3D 盒 / 子程序框 = 库表、存储
        "cylinder" | "box3d" | "subroutine" | "sql_table" | "package" => Some("data"),
        "queue" | "cloud" | "person" | "component" => Some("ext"),
        "stadium" | "circle" | "doublecircle" | "oval" => Some("entry"),
        "note" => Some("note"),
        _ => None,
    }
}


/// DOT 里**显式写出来**的 shape 才有意义：Graphviz 默认所有节点都是 ellipse，
/// 把"没写 shape"当成入口节点会让整张图全变入口色。
fn role_from_dot_shape(shape: &str) -> Option<&'static str> {
    match shape.to_ascii_lowercase().as_str() {
        "diamond" | "mdiamond" => Some("decide"),
        "cylinder" | "box3d" => Some("data"),
        "component" => Some("ext"),
        "doublecircle" | "circle" | "oval" => Some("entry"),
        "note" => Some("note"),
        _ => None,
    }
}

fn role_from_d2_shape(shape: &str) -> Option<&'static str> {
    match shape.to_ascii_lowercase().replace(' ', "_").as_str() {
        "diamond" | "hexagon" => Some("decide"),
        "cylinder" | "sql_table" | "package" => Some("data"),
        "queue" | "cloud" | "person" => Some("ext"),
        "oval" | "circle" => Some("entry"),
        "note" => Some("note"),
        _ => None,
    }
}

/* ------------------------------------------------------------------ 入口 */

/// 按色系重排一份正文。**纯函数**：不读会话、不改文档，调用方决定写不写回。
pub fn apply(
    body: &str,
    format: FormatId,
    palette_id: &str,
    dark: bool,
    edges: bool,
    mode: PaletteMode,
) -> Result<PaletteApplyRes, String> {
    let seed = find(palette_id)
        .ok_or_else(|| format!("没有这个色系：「{palette_id}」（可选：{}）", ids().join(" / ")))?;
    match format {
        FormatId::Mermaid => apply_mermaid(body, seed, dark, edges, mode),
        FormatId::Dot => apply_dot(body, seed, dark, edges, mode),
        FormatId::D2 => apply_d2(body, seed, dark, edges, mode),
        FormatId::Drawio => apply_drawio(body, seed, dark, edges, mode),
        FormatId::Excalidraw => apply_excalidraw(body, seed, dark, edges, mode),
        // PlantUML 第一版不上色：原样返回（changed=false），与画布型同一口径
        FormatId::PlantUml => Ok(PaletteApplyRes {
            changed: false,
            body: body.to_string(),
            applied: 0,
            skipped: 0,
            styles_removed: 0,
        }),
    }
}

/// 清除配色：把程序生成的那一段**整块**删掉。
///
/// 与「关闭自动配色」的区别：那个只是不再上色，已经写进文档的 `classDef` 会一直留着；
/// 这里是真正把它拿掉。手写样式/用户自己的 class **一个都不碰** —— 我们只删自己写的标记。
///
/// 画布型（drawio / Excalidraw）没有注释块：按元素里存的 `dgmOriginal`
/// 恢复原色、删掉标记；没有标记就返回"没变"。
pub fn clear(body: &str, format: FormatId) -> PaletteApplyRes {
    match format {
        FormatId::Drawio => return clear_drawio(body),
        FormatId::Excalidraw => return clear_excalidraw(body),
        // PlantUML 第一版没有配色块：原样返回"没变"（不能落到下面的 unreachable!）
        FormatId::PlantUml => {
            return PaletteApplyRes {
                changed: false,
                body: body.to_string(),
                applied: 0,
                skipped: 0,
                styles_removed: 0,
            }
        }
        _ => {}
    }
    let (begin, end) = match format {
        FormatId::Mermaid => ("%% dgm-palette:begin", "%% dgm-palette:end"),
        FormatId::Dot => ("// dgm-palette:begin", "// dgm-palette:end"),
        FormatId::D2 => ("# dgm-palette:begin", "# dgm-palette:end"),
        FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => unreachable!(),
    };
    let (out, removed) = strip_block(body, begin, end);
    PaletteApplyRes {
        changed: removed && out != body,
        body: if removed { out } else { body.to_string() },
        applied: 0,
        skipped: 0,
        styles_removed: 0,
    }
}

/* ------------------------------------------------------------------ 检测 */

/// 文件里那块色系标记属于哪个色系。
///
/// 新块第一行带 `id=<id>`；老块（3.11.3/3.11.4 早期）只有中文名，按名字反向匹配 ——
/// 兼容它们不是洁癖：用户盘上已经有那种文件了。
pub fn block_palette(body: &str, format: FormatId) -> Option<String> {
    match format {
        FormatId::Drawio => return drawio_block_palette(body),
        FormatId::Excalidraw => return excalidraw_block_palette(body),
        FormatId::PlantUml => return None,
        _ => {}
    }
    let marker = match format {
        FormatId::Mermaid => "%% dgm-palette:begin",
        FormatId::Dot => "// dgm-palette:begin",
        FormatId::D2 => "# dgm-palette:begin",
        FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => unreachable!(),
    };
    let line = body.lines().find(|l| l.trim_start().starts_with(marker))?;
    if let Some(rest) = line.split("id=").nth(1) {
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if is_known(&id) {
            return Some(id);
        }
    }
    // 老块：靠中文名反查
    SEEDS.iter().find(|s| line.contains(s.zh)).map(|s| s.id.to_string())
}

/// 探测：已经烘焙过就照它，否则按图的内容挑一个。
pub fn probe(body: &str, format: FormatId) -> PaletteProbe {
    if matches!(format, FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml) {
        return PaletteProbe { baked: block_palette(body, format), suggested: None, why: None };
    }
    if let Some(baked) = block_palette(body, format) {
        return PaletteProbe { baked: Some(baked), suggested: None, why: None };
    }
    let (id, why) = suggest(body, format).unwrap_or(("pine", "default"));
    PaletteProbe {
        baked: None,
        suggested: Some(id.to_string()),
        why: Some(why.to_string()),
    }
}

/// "这份图适合哪个色系"——**本地、确定、可解释**，不发请求。
///
/// 依据只有两类信号（都不猜语义，只看图里已经有的东西）：
///   1. 角色占比：数据/存储多 → 黛蓝；异常多 → 赭石；外部接口多 → 橄榄；
///   2. 标签词表：界面/页面/交互 → 藕紫；其余落到品牌松绿。
/// 钨灰不参与自动选择：它是"线框/打印"档，自动挑过去会让人以为图坏了。
fn suggest(body: &str, format: FormatId) -> Option<(&'static str, &'static str)> {
    let (role_counts, text) = collect_signals(body, format)?;
    let total: usize = role_counts.values().sum();
    if total == 0 {
        return None;
    }
    let share = |r: &str| role_counts.get(r).copied().unwrap_or(0) as f32 / total as f32;
    if share("data") >= 0.30 {
        return Some(("indigo", "data"));
    }
    if share("risk") >= 0.15 {
        return Some(("ochre", "risk"));
    }
    if share("ext") >= 0.30 {
        return Some(("olive", "ext"));
    }
    let lower = text.to_lowercase();
    const UI_WORDS: [&str; 6] = ["页面", "界面", "按钮", "交互", "screen", "ui"];
    if UI_WORDS.iter().any(|w| lower.contains(w)) {
        return Some(("lotus", "ui"));
    }
    Some(("pine", "default"))
}

/// 取"角色分布 + 全部标签文本"（三种格式各走自己的扫描器；画布型没有信号）。
fn collect_signals(
    body: &str,
    format: FormatId,
) -> Option<(std::collections::BTreeMap<String, usize>, String)> {
    use std::collections::BTreeMap;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut text = String::new();
    match format {
        FormatId::Mermaid => {
            let facts = convert::flow_facts(body).ok()?;
            for n in &facts.nodes {
                let role = n
                    .classes
                    .iter()
                    .find_map(|c| role_of_class(c))
                    .or_else(|| role_from_shape(&n.shape.key()))
                    .or_else(|| {
                        if n.group.is_some() {
                            None // 分组优先于标签推断
                        } else {
                            n.label.as_deref().and_then(role_from_label)
                        }
                    })
                    .unwrap_or("main");
                *counts.entry(role.to_string()).or_default() += 1;
                if let Some(l) = &n.label {
                    text.push_str(l);
                    text.push(' ');
                }
            }
        }
        FormatId::Dot => {
            for n in dot_nodes(body) {
                let role = dot_role(&n).unwrap_or("main");
                *counts.entry(role.to_string()).or_default() += 1;
                if let Some(l) = n.attrs.get("label") {
                    text.push_str(l);
                    text.push(' ');
                }
            }
        }
        FormatId::D2 => {
            for n in d2_nodes(body).nodes {
                let role = n
                    .role
                    .or_else(|| n.shape.as_deref().and_then(role_from_d2_shape))
                    .unwrap_or("main");
                *counts.entry(role.to_string()).or_default() += 1;
                if let Some(l) = &n.label {
                    text.push_str(l);
                    text.push(' ');
                }
            }
        }
        FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => return None,
    }
    Some((counts, text))
}

/* ------------------------------------------------------------------ 源码标注 */

/// 源码窗格的"行 → 角色"标注：这一行上有哪些节点、各会被染成什么色。
///
/// 为什么由后端算：角色是**推断**出来的（显式标记 > 形状 > 标签词 > 分组 > 主链路），
/// 前端再写一份就是第二套规则；而且"这个节点会不会被上色"还取决于它有没有手写颜色，
/// 只有展开器自己知道。这里直接复用 `apply` 的判定（`plan` + 同样的入参），
/// 所以标出来的颜色**必然**等于真渲染出来的颜色 —— 连分组色轮也是同一份计算。
///
/// 返回按行号升序；同一行多个节点按出现顺序。
pub fn annotate(body: &str, format: FormatId, dark: bool) -> Vec<PaletteLine> {
    let (base, _) = match format {
        FormatId::Mermaid => strip_block(body, "%% dgm-palette:begin", "%% dgm-palette:end"),
        FormatId::Dot => strip_block(body, "// dgm-palette:begin", "// dgm-palette:end"),
        FormatId::D2 => strip_block(body, "# dgm-palette:begin", "# dgm-palette:end"),
        FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => return Vec::new(),
    };

    // 分组名的结构顺序（与 `apply` 同一份编号）
    let mut order: Vec<String> = Vec::new();
    // 节点：(id, 行号, 显式角色, 是否已有颜色, 标签, 形状, 分组)
    let mut nodes: Vec<(
        String,
        u32,
        Option<&'static str>,
        bool,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = Vec::new();
    match format {
        FormatId::Mermaid => match convert::flow_facts(&base) {
            Ok(facts) => {
                order = facts.subgraphs.iter().map(|(_, n)| n.clone()).collect();
                for n in &facts.nodes {
                    let explicit = n.classes.iter().find_map(|c| role_of_class(c));
                    let colored = n.styled
                        || n
                            .classes
                            .iter()
                            .any(|c| !c.starts_with(ROLE_PREFIX) && facts.colored_classes.contains(c));
                    nodes.push((
                        n.id.clone(),
                        n.line,
                        explicit,
                        colored,
                        n.label.clone(),
                        Some(n.shape.key().to_string()),
                        n.group.clone(),
                    ));
                }
            }
            Err(_) => return Vec::new(), // 解析不了就没有标注（预览那边也会报错）
        },
        FormatId::Dot => {
            for n in dot_nodes(&base) {
                nodes.push((
                    n.id.clone(),
                    n.line,
                    dot_role(&n),
                    dot_is_colored(&n),
                    n.attrs.get("label").cloned(),
                    n.attrs.get("shape").cloned(),
                    n.group.clone(),
                ));
            }
        }
        FormatId::D2 => {
            for n in d2_nodes(&base).nodes {
                let explicit = n
                    .role
                    .or_else(|| n.shape.as_deref().and_then(role_from_d2_shape));
                nodes.push((
                    n.id.clone(),
                    n.line,
                    explicit,
                    n.has_fill,
                    n.label.clone(),
                    None,
                    n.group.clone(),
                ));
            }
        }
        FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => return Vec::new(),
    }

    // 与 `apply` 用同一套判定：被跳过的（已有颜色）不在 `by_slot` 里
    let (by_slot, _, group_count) = plan(
        nodes
            .iter()
            .map(|(id, _, explicit, colored, label, shape, group)| {
                (
                    id.clone(),
                    *explicit,
                    *colored,
                    label.clone(),
                    shape.as_deref(),
                    group.clone(),
                )
            }),
        PaletteMode::OnlyUncolored,
        &order,
    );
    let groups = group_count.max(1);
    // 与 `apply` 同源：文档里已有我们那块就按块里的色系，没有就按建议色系。
    // 块要从**原始正文**里认：`base` 是剥掉块之后的文本，对它调 block_palette 永远
    // 拿到 None，源码窗格的行首色块就会一直画成建议色/松绿（选了别的色系也不变）。
    let auto = block_palette(body, format)
        .or_else(|| suggest(&base, format).map(|(id, _)| id.to_string()))
        .unwrap_or_else(|| "pine".to_string());
    let seed = find(&auto).unwrap_or_else(|| find("pine").expect("pine 一定存在"));
    let mut slot_of: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let mut colors: std::collections::HashMap<&str, (String, String, String)> =
        std::collections::HashMap::new();
    for (slot, ids) in &by_slot {
        let c = slot_swatch(seed, slot, dark, groups);
        for id in ids {
            slot_of.insert(id.as_str(), slot);
            colors.insert(id.as_str(), c.clone());
        }
    }

    // 按行分组（行号 0 = 解析器没记到行，跳过）
    let mut lines: BTreeMap<u32, Vec<PaletteNode>> = BTreeMap::new();
    for (id, line, ..) in &nodes {
        if *line == 0 {
            continue;
        }
        let c = colors.get(id.as_str());
        lines.entry(*line).or_default().push(PaletteNode {
            id: id.clone(),
            role: slot_of.get(id.as_str()).map(|r| r.to_string()),
            fill: c.map(|c| c.0.clone()),
            stroke: c.map(|c| c.1.clone()),
        });
    }
    lines
        .into_iter()
        .map(|(line, nodes)| PaletteLine { line, nodes })
        .collect()
}

/* ------------------------------------------------------------------ 清洗前的体检 */

/// 我们那块**之外**还剩多少处颜色痕迹。
///
/// 为什么需要它：`clear()` 只删自己生成的那一段。用户手写的 `style`、模型自己加的
/// `fillcolor`、从别处粘来的配色，它一概不碰（也就清不掉）。于是"点「无」之后图还是花的"
/// —— 这个函数回答"还剩几处"，有模型时再交给模型去删。
pub fn color_traces(body: &str, format: FormatId) -> usize {
    let (base, _) = match format {
        FormatId::Mermaid => strip_block(body, "%% dgm-palette:begin", "%% dgm-palette:end"),
        FormatId::Dot => strip_block(body, "// dgm-palette:begin", "// dgm-palette:end"),
        FormatId::D2 => strip_block(body, "# dgm-palette:begin", "# dgm-palette:end"),
        FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => (body.to_string(), false),
    };
    let mut n = 0usize;
    for line in base.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with('#') || t.starts_with("%%") {
            continue; // 注释不算（我们自己的块已经被剥掉了）
        }
        let hit = match format {
            FormatId::Mermaid => {
                (t.starts_with("style ") || t.starts_with("classDef ") || t.starts_with("linkStyle"))
                    && (t.contains("fill:") || t.contains("stroke:") || t.contains("color:"))
            }
            FormatId::Dot => {
                t.contains("fillcolor")
                    || t.contains("fontcolor")
                    || t.contains("bgcolor")
                    || t.contains("color=")
            }
            FormatId::D2 => {
                t.contains("style.fill")
                    || t.contains("style.stroke")
                    || t.contains("style.font-color")
            }
            FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => false,
        };
        if hit {
            n += 1;
        }
    }
    n
}

/// 结构签名：节点 id（排序去重）+ 边数。
///
/// 只用来回答一个问题：「模型清洗完，结构还是原来那张图吗？」
/// 颜色不在里面 —— 这正是我们要允许它变化的部分。
pub fn structure_sig(body: &str, format: FormatId) -> Option<String> {
    let (base, _) = match format {
        FormatId::Mermaid => strip_block(body, "%% dgm-palette:begin", "%% dgm-palette:end"),
        FormatId::Dot => strip_block(body, "// dgm-palette:begin", "// dgm-palette:end"),
        FormatId::D2 => strip_block(body, "# dgm-palette:begin", "# dgm-palette:end"),
        FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => return None,
    };
    let mut ids: Vec<String> = match format {
        FormatId::Mermaid => convert::flow_facts(&base).ok()?.nodes.into_iter().map(|n| n.id).collect(),
        FormatId::Dot => dot_nodes(&base).into_iter().map(|n| n.id).collect(),
        FormatId::D2 => d2_nodes(&base).nodes.into_iter().map(|n| n.id).collect(),
        FormatId::Drawio | FormatId::Excalidraw | FormatId::PlantUml => return None,
    };
    ids.sort();
    ids.dedup();
    Some(ids.join(","))
}

/// 体检：还剩多少处颜色痕迹 + 结构签名。
pub fn scan(body: &str, format: FormatId) -> PaletteScan {
    PaletteScan { traces: color_traces(body, format), sig: structure_sig(body, format) }
}

/// 收集"这批节点各自是什么角色"，并把要不要跳过一起算出来。
///
/// 返回 (槽位 → 节点列表, 跳过的个数, 分组总数)。**顺序稳定**（BTreeMap + 文档顺序），
/// 这样同一份文档两次展开产出的字节完全一致 —— 幂等是靠这个成立的。
fn plan<'a>(
    nodes: impl IntoIterator<Item = (String, Option<&'static str>, bool, Option<String>, Option<&'a str>, Option<String>)>,
    mode: PaletteMode,
    // 文档里分组名的**结构顺序**（Mermaid 的 subgraph 出现顺序）。有它的话，
    // 只包着子分组的"外壳"也能拿到自己的编号 —— 否则那些框永远没有颜色。
    group_order: &[String],
) -> (BTreeMap<String, Vec<String>>, usize, usize) {
    let nodes: Vec<_> = nodes.into_iter().collect();
    // 编号按结构顺序定：同一份文档重跑得到同一套编号（幂等的前提）
    let mut group_idx: BTreeMap<String, usize> = BTreeMap::new();
    for g in group_order {
        let n = group_idx.len();
        group_idx.entry(g.clone()).or_insert(n);
    }
    for (_, _, _, _, _, group) in &nodes {
        if let Some(g) = group {
            let n = group_idx.len();
            group_idx.entry(g.clone()).or_insert(n);
        }
    }
    let group_count = group_idx.len();
    let mut by_slot: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut skipped = 0usize;
    for (id, explicit, colored, label, shape, group) in nodes {
        if mode == PaletteMode::OnlyUncolored && colored && explicit.is_none() {
            skipped += 1;
            continue;
        }
        // 优先级：显式角色 > 形状 > **分组** > 标签推断 > 主链路。
        //
        // 分组为什么高于标签：`subgraph` / 容器是作者**亲手写的结构**，而标签只是我们
        // 对几个词做子串匹配（`数据`/`外部`/`失败`…）。分层架构图里几乎每个标签都带"数据"，
        // 让标签优先会把 94 个节点全染成同一个 `data` 紫 —— 比"一片 main"更糟。
        let slot = match explicit.or_else(|| shape.and_then(role_from_shape)) {
            Some(r) => r.to_string(),
            None => match group.and_then(|g| group_idx.get(&g).copied()) {
                Some(i) => format!("g{i}"),
                None => match label.as_deref().and_then(role_from_label) {
                    Some(r) => r.to_string(),
                    None => "main".to_string(),
                },
            },
        };
        by_slot.entry(slot).or_default().push(id);
    }
    (by_slot, skipped, group_count)
}

/// 找到 DOT 里**深度归零**的那个收尾 `}` 的字节偏移（`rfind('}')` 的正确替代）。
///
/// `rfind('}')` 会把色块插进尾部注释里的 `}`（审计 2026-11-03 M-15）：
/// `digraph { … }` 之后跟一句 `# 备注：{v1} 生成` 时，块落到了图**外面**、
/// 那条注释还被拦腰截断 ⇒ graphviz 直接语法错。
/// 这里跳过双引号字符串（含 `\"`）、`<…>` HTML 标签（Graphviz 的 label 语法，
/// 内部可以有 `{` / `}`）、`//` 与 `/* */` 注释、行首的 `#` 预处理行，
/// 只认真正的花括号。取值靠后的那个深度 0 的 `}`（正常 DOT 只有一个）。
fn dot_closing_brace(src: &str) -> Option<usize> {
    let b = src.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut found: Option<usize> = None;
    let mut in_string = false;
    let mut html = 0usize;
    let mut line_start = true;
    while i < b.len() {
        let c = b[i];
        if in_string {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if html > 0 {
            if c == b'<' {
                html += 1;
            } else if c == b'>' {
                html -= 1;
            }
            line_start = false;
            i += 1;
            continue;
        }
        if c == b'\n' {
            line_start = true;
            i += 1;
            continue;
        }
        if c == b' ' || c == b'\t' || c == b'\r' {
            i += 1;
            continue;
        }
        let was_line_start = line_start;
        line_start = false;
        match c {
            b'"' => in_string = true,
            b'<' => html = 1,
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                continue;
            }
            // `#` 只在**行首**才是预处理指令；出现在行中间时别当注释
            b'#' if was_line_start => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    found = Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    found
}

fn strip_block<'a>(body: &'a str, begin: &str, end: &str) -> (String, bool) {
    if !body.contains(begin) {
        return (body.to_string(), false);
    }
    let mut out = String::with_capacity(body.len());
    let mut inside = false;
    let mut removed = false;
    for line in body.lines() {
        let t = line.trim();
        if !inside && t.starts_with(begin) {
            inside = true;
            removed = true;
            continue;
        }
        if inside {
            if t.starts_with(end) || t.contains(end) {
                inside = false;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    // **块没闭合就当没有块**（审计 2026-11-03 M-14）。
    //
    // 原来 EOF 时 `inside` 仍为 true 也不管，照样返回 `removed = true` —— 于是
    // 「begin 之后没有配对 end」的文档会被**吞掉标记之后的全部内容**并落盘。
    // 触发很现实：把两份图合并（其中一份带着色块）、手工删掉文件末尾的 `end` 行、
    // 或 AI 清洗把 `end` 那行改掉，再点「清除配色」/「重新配色」就丢内容。
    // 宁可不清（原样返回、`removed=false`），也不能吃用户的正文。
    if inside {
        return (body.to_string(), false);
    }
    // 去掉块被删掉后尾部多出来的空行（只留一个换行收尾）
    while out.ends_with("\n\n") {
        out.pop();
    }
    (out, removed)
}


/* ------------------------------------------------------------------ Mermaid */

fn apply_mermaid(
    body: &str,
    seed: &Seed,
    dark: bool,
    edges: bool,
    mode: PaletteMode,
) -> Result<PaletteApplyRes, String> {
    // **先剥掉自己上次生成的块再扫描**：块里有 `linkStyle` 与 `class …`，
    // 让它们参与"这份图现在长什么样"的判断会把幂等性弄坏（换色系时还会读到自己写的类）。
    let (base, _) = strip_block(body, "%% dgm-palette:begin", "%% dgm-palette:end");
    let facts = convert::flow_facts(&base)?;
    if facts.nodes.is_empty() {
        return Ok(PaletteApplyRes { body: body.to_string(), changed: false, applied: 0, skipped: 0, styles_removed: 0 });
    }
    let items = facts.nodes.iter().map(|n| {
        let explicit = n.classes.iter().find_map(|c| role_of_class(c));
        // "已有颜色"必须是**真的带颜色**：删掉 classDef 之后残留的 `:::catalog` 不该拦配色
        // （以前只要"有类就算有颜色"，把你清过的图又悄悄跳掉八成节点）。
        let colored = n.styled
            || n
                .classes
                .iter()
                .any(|c| !c.starts_with(ROLE_PREFIX) && facts.colored_classes.contains(c));
        (
            n.id.clone(),
            explicit,
            colored,
            n.label.clone(),
            Some(n.shape.key()),
            n.group.clone(),
        )
    });
    let order: Vec<String> = facts.subgraphs.iter().map(|(_, n)| n.clone()).collect();
    let (by_slot, skipped, group_count) = plan(items, mode, &order);

    let mut out = base;
    let mut styles_removed = 0usize;
    if mode == PaletteMode::All {
        let colored_ids: Vec<&String> = by_slot.values().flatten().collect();
        let (next, dropped) = drop_style_statements(&out, &colored_ids);
        out = next;
        styles_removed = dropped;
    }

    let mut block = String::from("%% dgm-palette:begin id=");
    block.push_str(seed.id);
    block.push_str("（Diagramon 自动配色 · ");
    block.push_str(seed.zh);
    block.push_str(if dark { " · 暗色" } else { " · 亮色" });
    block.push_str("）\n");
    let groups = group_count.max(1);
    let mut applied = 0usize;
    for (slot, ids) in &by_slot {
        let (fill, stroke, text) = slot_swatch(seed, slot, dark, groups);
        block.push_str(&format!(
            "classDef {} fill:{fill},stroke:{stroke},color:{text}\n",
            role_class(slot)
        ));
        applied += ids.len();
        block.push_str(&format!("class {} {}\n", ids.join(","), role_class(slot)));
    }
    // 分组还要把**框**染上同色相：只染节点的话，"分区"感全靠节点自己，
    // 一眼看过去仍然是几个大白框。`style <subgraphId>` 是 Mermaid 唯一能给框上色的方式
    // （只有标题、没有引用名的 subgraph 引用不了，跳过）。
    let mut group_idx: BTreeMap<&str, usize> = BTreeMap::new();
    for g in &order {
        let k = group_idx.len();
        group_idx.entry(g.as_str()).or_insert(k);
    }
    for n in &facts.nodes {
        if let Some(g) = &n.group {
            let k = group_idx.len();
            group_idx.entry(g.as_str()).or_insert(k);
        }
    }
    for (id, name) in &facts.subgraphs {
        let Some(id) = id else { continue };
        let Some(i) = group_idx.get(name.as_str()) else { continue };
        let (fill, stroke, text) = frame_swatch(seed, *i, groups, dark);
        block.push_str(&format!("style {id} fill:{fill},stroke:{stroke},color:{text}\n"));
    }
    // 连线统一跟随色系。**用 init 指令而不是 `linkStyle default`**：后者只改 `stroke`，
    // 箭头（marker）仍是主题的 #333，肉眼能看到"线是灰绿、箭头是深灰"的错位；
    // `themeVariables.lineColor` 把线和箭头一起换掉（mermaid 12 实测两种位置都生效）。
    if edges {
        let line = edge_swatch(seed, dark);
        block.push_str(&format!(
            "%%{{init: {{'themeVariables': {{'lineColor': '{line}'}}}}}}%%\n"
        ));
    }
    block.push_str("%% dgm-palette:end\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&block);

    Ok(PaletteApplyRes { changed: out != body, body: out, applied, skipped, styles_removed })
}

/// 删掉 `style <id> …` 语句（只针对这批节点）。返回 (新正文, 删了几条)。
///
/// 为什么必须删：Mermaid 里 `style` 的优先级**高于** `classDef`，不删的话"整篇重排"
/// 对这类节点等于没生效。
fn drop_style_statements(body: &str, ids: &[&String]) -> (String, usize) {
    let mut out = String::with_capacity(body.len());
    let mut dropped = 0usize;
    for line in body.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("style ") {
            let target = rest.split_whitespace().next().unwrap_or("");
            if ids.iter().any(|id| id.as_str() == target) {
                dropped += 1;
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    (out, dropped)
}

/* ------------------------------------------------------------------ DOT */

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DotNode {
    id: String,
    /// 首次出现的行号（1 基），给源码窗格的"行 → 角色"标注用
    line: u32,
    /// 所属 cluster（`subgraph cluster_x {` 的最内层）
    group: Option<String>,
    /// 合并后的属性（后出现的覆盖前面的）
    attrs: BTreeMap<String, String>,
}

/// 扫出 DOT 里的节点与属性。
///
/// 只认我们需要的：节点 id、属性表。**边**上的属性会被跳过（DOT 里 `A -> B [x]` 的
/// `[x]` 属于边不属于节点，误当节点属性会让我们错误地判断"这个节点已经有颜色了"）。
fn dot_nodes(body: &str) -> Vec<DotNode> {
    let src = strip_dot_comments(body);
    let chars: Vec<char> = src.chars().collect();
    let mut out: Vec<DotNode> = Vec::new();
    let mut i = 0usize;
    let mut in_edge = false; // 当前语句是边（属性归边）
    // `subgraph cluster_x { … }` 的嵌套栈：节点归属取最内层
    let mut groups: Vec<String> = Vec::new();
    let mut pending_group: Option<String> = None; // 刚读到 subgraph 后面的名字，等 `{` 确认
    let mut expect_subgraph = false;
    let mut line: u32 = 1; // 扫描到第几行（`\n` 自增）
    let mut skip_next_atom = false; // `digraph G` / `subgraph cluster_x`：下一个原子不是节点
    let mut skip_next_bracket = false; // `node [shape=…]` / `edge [...]`：默认属性
    let mut expect_value = false; // 刚读过 `key=`

    while i < chars.len() {
        let c = chars[i];
        if c == '\n' {
            line += 1;
            in_edge = false;
            // `subgraph` 后面必须紧跟名字再跟 `{`；换行/分号就说明那里没有名字
            expect_subgraph = false;
            pending_group = None;
            i += 1;
            continue;
        }
        if c == '{' {
            in_edge = false;
            // 匿名子图（`subgraph { … }`）没有名字：不能把里面第一个节点当成组名
            expect_subgraph = false;
            // `digraph` 之后紧跟 `{` 说明**图名不存在**（`digraph { … }` 是标准写法），
            // 那个"吃掉下一个原子"的标志必须在这里清掉（审计 2026-11-03 M-16）：
            // 不清的话它会被第一个真节点吃掉，`digraph { a -> b }` 里的 `a` 永不上色；
            // `strict digraph {` 更糟（标志被设两次、只消费一次）。
            // `skip_next_bracket` 同理：`graph { … }` 之后紧跟的 `[` 属于第一个节点。
            skip_next_atom = false;
            skip_next_bracket = false;
            if let Some(g) = pending_group.take() {
                groups.push(g);
            }
            i += 1;
            continue;
        }
        if c == '}' {
            in_edge = false;
            groups.pop();
            i += 1;
            continue;
        }
        if c == ';' {
            in_edge = false;
            expect_subgraph = false;
            pending_group = None;
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '[' {
            let (attrs_text, next) = read_bracket(&chars, i);
            if !skip_next_bracket && !in_edge {
                if let Some(last) = out.last_mut() {
                    merge_dot_attrs(&mut last.attrs, &attrs_text);
                }
            }
            skip_next_bracket = false;
            i = next;
            continue;
        }
        if c == '-' && i + 1 < chars.len() && (chars[i + 1] == '>' || chars[i + 1] == '-') {
            // `->` / `--`，可能带 `dir=back` 之类的方括号前缀，这里只在链内翻转状态
            i += 2;
            in_edge = true;
            continue;
        }
        if c == '=' {
            i += 1;
            continue;
        }
        // 读一个原子（裸标识符或引号串）
        if c == '"' {
            let (text, next) = read_quoted(&chars, i);
            i = next;
            if expect_value {
                expect_value = false;
                continue;
            }
            if skip_next_atom {
                skip_next_atom = false;
                continue;
            }
            push_dot_node(&mut out, &text, line, groups.last().map(|s| s.as_str()));
            continue;
        }
        let (atom, next) = read_bare(&chars, i);
        if atom.is_empty() {
            i += 1;
            continue;
        }
        i = next;
        // 往前看：`key=` 是属性赋值，不是节点
        let mut k = i;
        while k < chars.len() && chars[k].is_whitespace() {
            k += 1;
        }
        if k < chars.len() && chars[k] == '=' {
            expect_value = true;
            continue;
        }
        if expect_value {
            expect_value = false;
            continue;
        }
        let lower = atom.to_ascii_lowercase();
        if expect_subgraph {
            expect_subgraph = false;
            pending_group = Some(atom.clone());
            continue;
        }
        match lower.as_str() {
            "digraph" | "strict" => {
                skip_next_atom = true;
                continue;
            }
            "subgraph" => {
                expect_subgraph = true;
                continue;
            }
            "graph" | "node" | "edge" => {
                // `graph [..]` / `node [..]`：默认属性，别挂到上一个节点上
                skip_next_bracket = true;
                continue;
            }
            _ => {}
        }
        if skip_next_atom {
            skip_next_atom = false;
            continue;
        }
        push_dot_node(&mut out, &atom, line, groups.last().map(|s| s.as_str()));
    }
    out
}

fn push_dot_node(out: &mut Vec<DotNode>, id: &str, line: u32, group: Option<&str>) {
    if let Some(n) = out.iter_mut().find(|n| n.id == id) {
        let _ = n; // 已存在：属性后面再合并
        return;
    }
    out.push(DotNode { id: id.to_string(), line, group: group.map(str::to_string), attrs: BTreeMap::new() });
}

fn read_quoted(chars: &[char], start: usize) -> (String, usize) {
    let mut i = start + 1;
    let mut s = String::new();
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            s.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == '"' {
            return (s, i + 1);
        }
        s.push(c);
        i += 1;
    }
    (s, i)
}

fn read_bare(chars: &[char], start: usize) -> (String, usize) {
    let mut i = start;
    let mut s = String::new();
    while i < chars.len() {
        let c = chars[i];
        let ok = c.is_alphanumeric() || c == '_' || c == '.' || (!c.is_ascii() && !c.is_whitespace());
        if !ok {
            break;
        }
        s.push(c);
        i += 1;
    }
    (s, i)
}

/// 读一个方括号属性表（支持嵌套与引号），返回 (内容, 下一个位置)。
fn read_bracket(chars: &[char], start: usize) -> (String, usize) {
    let mut i = start;
    let mut depth = 0usize;
    let mut s = String::new();
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            if c == '\\' {
                i += 1;
            } else if c == q {
                quote = None;
            }
            s.push(c);
            i += 1;
            continue;
        }
        match c {
            '"' => {
                quote = Some('"');
                s.push(c);
            }
            '[' => {
                depth += 1;
                if depth > 1 {
                    s.push(c);
                }
            }
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return (s, i + 1);
                }
                s.push(c);
            }
            _ => s.push(c),
        }
        i += 1;
    }
    (s, i)
}

fn merge_dot_attrs(into: &mut BTreeMap<String, String>, attrs_text: &str) {
    for (k, v) in split_dot_attrs(attrs_text) {
        into.insert(k, v);
    }
}

fn split_dot_attrs(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut push = |chunk: &str| {
        let t = chunk.trim();
        if t.is_empty() {
            return;
        }
        match t.split_once('=') {
            Some((k, v)) => out.push((
                k.trim().trim_matches('"').to_ascii_lowercase(),
                v.trim().trim_matches('"').to_string(),
            )),
            None => out.push((t.trim_matches('"').to_ascii_lowercase(), "true".into())),
        }
    };
    for c in text.chars() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            ',' | ';' => {
                push(&cur);
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    push(&cur);
    out
}

fn strip_dot_comments(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            // 引号串原样抄（里面的 // 不是注释）
            out.push(c);
            while let Some(c2) = chars.next() {
                out.push(c2);
                if c2 == '\\' {
                    if let Some(c3) = chars.next() {
                        out.push(c3);
                    }
                    continue;
                }
                if c2 == '"' {
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            for c2 in chars.by_ref() {
                if c2 == '\n' {
                    out.push('\n');
                    break;
                }
            }
            continue;
        }
        if c == '#' {
            for c2 in chars.by_ref() {
                if c2 == '\n' {
                    out.push('\n');
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev = '\0';
            for c2 in chars.by_ref() {
                if prev == '*' && c2 == '/' {
                    break;
                }
                prev = c2;
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn dot_role(node: &DotNode) -> Option<&'static str> {
    if let Some(raw) = node.attrs.get("palette_role") {
        let r = raw.trim();
        let r = r.strip_prefix(ROLE_PREFIX).unwrap_or(r);
        if let Some(known) = ROLES.iter().copied().find(|k| *k == r) {
            return Some(known);
        }
    }
    if let Some(shape) = node.attrs.get("shape") {
        if let Some(role) = role_from_dot_shape(shape) {
            return Some(role);
        }
    }
    node.attrs.get("label").and_then(|l| role_from_label(l))
}

fn dot_is_colored(node: &DotNode) -> bool {
    node.attrs.contains_key("fillcolor") || node.attrs.contains_key("bgcolor")
}

fn apply_dot(
    body: &str,
    seed: &Seed,
    dark: bool,
    edges: bool,
    mode: PaletteMode,
) -> Result<PaletteApplyRes, String> {
    // 同 Mermaid：先剥块再扫描，否则上一轮写进去的 fillcolor 会被当成"用户已有颜色"，
    // 于是换色系时（only_uncolored）一个节点都不动 —— 看起来像"点了没反应"。
    let (base, _) = strip_block(body, "// dgm-palette:begin", "// dgm-palette:end");
    let nodes = dot_nodes(&base);
    if nodes.is_empty() {
        return Ok(PaletteApplyRes { body: body.to_string(), changed: false, applied: 0, skipped: 0, styles_removed: 0 });
    }
    let items = nodes.iter().map(|n| {
        (
            n.id.clone(),
            dot_role(n),
            dot_is_colored(n),
            n.attrs.get("label").cloned(),
            n.attrs.get("shape").map(|v| v.as_str()),
            n.group.clone(),
        )
    });
    let (by_slot, skipped, group_count) = plan(items, mode, &[]);

    // DOT 不用删任何东西：后出现的属性语句会覆盖先前的，所以"整篇重排"就是追加。
    // （Mermaid 的 `style` 语句优先级高于 classDef，那边才必须删。）
    let mut out = base;
    let styles_removed = 0usize;

    let mut block = String::from("  // dgm-palette:begin id=");
    block.push_str(seed.id);
    block.push_str("（Diagramon 自动配色 · ");
    block.push_str(seed.zh);
    block.push_str(if dark { " · 暗色" } else { " · 亮色" });
    block.push_str("）\n");
    let mut applied = 0usize;
    let by_id: BTreeMap<&str, &DotNode> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let groups = group_count.max(1);
    for (slot, ids) in &by_slot {
        let (fill, stroke, text) = slot_swatch(seed, slot, dark, groups);
        for id in ids {
            applied += 1;
            // 节点自己的 style 要保住（`rounded` / `dashed`…），只补一个 filled
            let mut styles: Vec<String> = by_id
                .get(id.as_str())
                .and_then(|n| n.attrs.get("style"))
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if !styles.iter().any(|s| s == "filled") {
                styles.insert(0, "filled".into());
            }
            block.push_str(&format!(
                "  {} [fillcolor=\"{fill}\", color=\"{stroke}\", fontcolor=\"{text}\", style=\"{}\"];\n",
                crate::convert::dot_id(id),
                styles.join(",")
            ));
        }
    }
    if edges {
        block.push_str(&format!("  edge [color=\"{}\"];\n", edge_swatch(seed, dark)));
    }
    block.push_str("  // dgm-palette:end\n");
    if applied == 0 {
        return Ok(PaletteApplyRes { body: body.to_string(), changed: false, applied: 0, skipped, styles_removed });
    }
    // 追加在 digraph 的收尾大括号之前（追加在文件末尾会被 Graphviz 当成语法错误）。
    //
    // 不能用 `rfind('}')`（审计 2026-11-03 M-15）：尾部注释里的 `}` 会把色块插到
    // **图外**并拦腰截断那条注释 —— `digraph { … }` 之后跟一句 `# 备注：{v1} 生成`
    // 就会产出语法错。改成花括号配平：跳过字符串 / HTML / 各种注释，取深度归零的那个 `}`。
    match dot_closing_brace(&out) {
        Some(pos) => {
            // 单行文档（`digraph G { a -> b }`）：收尾 `}` 与内容同行。色块的 begin/end
            // 标记必须**独占一行**，否则下一轮 strip_block 按行首认不出它，色块越积越多、
            // clear 也清不干净（审计 2026-12-07 CC-6）。所在行已有内容就先补换行。
            let line_start = out[..pos].rfind('\n').map(|p| p + 1).unwrap_or(0);
            let mut ins = String::new();
            if !out[line_start..pos].trim().is_empty() {
                ins.push('\n');
            }
            ins.push_str(&block);
            out.insert_str(pos, &ins);
        }
        None => {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&block);
        }
    }
    // strip_block 按行重建会补一个收尾换行；原文没有收尾换行（单行文档）时去掉它，
    // 否则第二次配色会因这一个换行判成"变了"，幂等被破坏（审计 2026-12-07 CC-6）。
    if !body.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    Ok(PaletteApplyRes { changed: out != body, body: out, applied, skipped, styles_removed })
}

/* ------------------------------------------------------------------ D2 */

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct D2Node {
    id: String,
    /// 首次出现的行号（1 基）
    line: u32,
    /// 所属容器（D2 的 `组名: { … }`，取最内层）
    group: Option<String>,
    /// **在文档里的引用名**：容器里的节点是点号路径（`容器.节点`，每段过 `d2_id`）。
    ///
    /// 样式必须写在 path 上（审计 2026-11-03 H-10）：写在裸 id 上，D2 会在**顶层**
    /// 造出一个同名新节点 —— 真节点一个都没上色，图上还凭空多出一整套重复节点。
    /// 这条不变量 `convert.rs` / `convert_dot.rs` 早就写进注释了，配色这边漏了。
    path: String,
    /// `class: xxx`（D2 的类引用）。用户自己的类里带填充色 ⇒ 这个节点算"已有颜色"
    class: Option<String>,
    role: Option<&'static str>,
    shape: Option<String>,
    label: Option<String>,
    has_fill: bool,
}

/// D2 的扫描结果：节点 + 边。
///
/// 边必须带上**运算符**（`->` / `--` / `<-`）：写回样式时用错运算符会被 D2 当成
/// 另一条边（用户看到的就是"一根箭头变成两根"），`--` 用 `->` 甚至直接语法错。
#[derive(Debug, Default)]
struct D2Scan {
    nodes: Vec<D2Node>,
    edges: Vec<D2Edge>,
}

#[derive(Debug)]
struct D2Edge {
    from: String,
    to: String,
    op: &'static str,
}

/// 容器声明行的 id：`accessLayer: "接入层"` → `accessLayer`，`"a:b": {` → `a:b`。
///
/// 只切**引号外**的第一个冒号：D2 的 id 允许带冒号（引号里），而标签里也可能有冒号。
fn d2_block_head_key(head: &str) -> String {
    let colon = crate::d2syntax::first_unquoted(head, ':').unwrap_or(head.len());
    crate::d2syntax::strip_one_quote_pair(head[..colon].trim())
        .trim()
        .to_string()
}

/// 登记一个节点，返回它在 `out` 里的下标。
///
/// 用 `idx_of` 做 O(1) 查重（审计 2026-11-03 M-22）：原来是 `out.iter().position(...)`，
/// 而 `palette_annotate` 在正文每次变化后 70 ms 就被调一次（`ui/js/editor.js`）——
/// 6000 节点的 DOT/D2 每次按键要跑 1.67 s 的纯线性扫描。
fn d2_touch(
    out: &mut Vec<D2Node>,
    idx_of: &mut std::collections::HashMap<String, usize>,
    id: &str,
    line: u32,
    groups: &[String],
) -> usize {
    // 裸名（剥**一对**外层引号）：文档里 `"my node": 甲` 的左侧带引号，而引用名由 `d2_id`
    // 统一决定 —— 不剥就会得到双重引号 `""my node""`。查重也按裸名走。
    // 只剥一对（审计 2026-12-07 CC-9）：`""a""` 的真名是 `"a"`，剥成 `a` 会与真节点对不上。
    let id = crate::d2syntax::strip_one_quote_pair(id);
    if let Some(&i) = idx_of.get(id) {
        return i;
    }
    // 引用名 = 容器路径 + 自己，每段都过 `d2_id`（带空格/点号/保留字的 id 必须加引号）
    let mut segs: Vec<String> = groups.iter().map(|g| crate::d2syntax::d2_id(g)).collect();
    segs.push(crate::d2syntax::d2_id(id));
    out.push(D2Node {
        id: id.to_string(),
        line,
        group: groups.last().cloned(),
        path: segs.join("."),
        ..Default::default()
    });
    let i = out.len() - 1;
    idx_of.insert(id.to_string(), i);
    i
}

/// 一条引用路径（`a -> b -> c` 或 `(a -> b)` 里的那串）落地成节点 + 边。
///
/// 边记的是**节点的 path** 与**运算符**，不是裸 id —— `apply_d2` 要把
/// `(pathA OP pathB)[i]` 原样写进样式块；只写 `(a -> b)` 会把带标签的边
/// 当成另一条新边，`--` 还会直接把语法写坏。
fn d2_record_path(
    out: &mut Vec<D2Node>,
    idx_of: &mut std::collections::HashMap<String, usize>,
    edges: &mut Vec<D2Edge>,
    path: &[String],
    ops: &[&'static str],
    line: u32,
    groups: &[String],
) {
    for seg in path {
        if d2_find_node(out, idx_of, seg).is_none() {
            d2_touch(out, idx_of, seg, line, groups);
        }
    }
    let resolved: Vec<String> = path
        .iter()
        .map(|s| {
            d2_find_node(out, idx_of, s)
                .map(|i| out[i].path.clone())
                .unwrap_or_else(|| crate::d2syntax::d2_id(crate::d2syntax::strip_one_quote_pair(s)))
        })
        .collect();
    for (i, w) in resolved.windows(2).enumerate() {
        if let Some(op) = ops.get(i) {
            edges.push(D2Edge { from: w[0].clone(), to: w[1].clone(), op });
        }
    }
}

/// 把边端点解析到**已登记节点**：先按完整 id，再按规范化后的点号路径，最后按末段 id。
///
/// 转出来的边一律写在文件末尾（容器外），端点是 `组.节点`；旧实现把整段当成一个
/// id 登记，写回样式时再整体加引号 —— D2 把 `"组.节点"` 当**一个普通节点名**，
/// 真正的那条边不存在，于是 `(…)[0].style.stroke` 报 “indexed edge does not exist”。
fn d2_find_node(
    out: &[D2Node],
    idx_of: &std::collections::HashMap<String, usize>,
    seg: &str,
) -> Option<usize> {
    let bare = crate::d2syntax::strip_one_quote_pair(seg);
    if let Some(&i) = idx_of.get(bare) {
        return Some(i);
    }
    let normalized = if bare.contains('.') {
        bare.split('.')
            .map(|p| crate::d2syntax::d2_id(crate::d2syntax::strip_one_quote_pair(p.trim())))
            .collect::<Vec<_>>()
            .join(".")
    } else {
        crate::d2syntax::d2_id(bare)
    };
    if let Some(i) = out.iter().position(|n| n.path == normalized) {
        return Some(i);
    }
    let last = bare.rsplit('.').next().unwrap_or(bare);
    idx_of.get(last).copied()
}

fn d2_nodes(body: &str) -> D2Scan {
    let mut out: Vec<D2Node> = Vec::new();
    let mut idx_of: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut edges: Vec<D2Edge> = Vec::new();
    // 首次见到就记下行号（同一节点后面再出现不改）
    let mut groups: Vec<String> = Vec::new();
    // `classes: { … }` / `style: { … }` 里面全是属性，不是节点。
    // 不拦的话 `fill: "#FFF1F0"`、`stroke-width: 2` 会被当成名叫 fill / stroke 的节点，
    // 然后给它们写 `fill.style.fill:` —— 图里凭空多出十几个假节点。
    let mut def_depth: usize = 0; // >0 = 当前在定义块里（值 = 进入时的 groups.len()）
    // `classes: { gov: { style: { fill: … } } }` 里真的设了颜色的类名
    let mut colored_classes: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 块字符串（`x: |md … |`）的行级状态（审计 2026-11-03 H-11）。
    //
    // 不认它的话，markdown 正文会被逐行当成节点写回源码：`正文里有个 { 花括号.style.fill: …`
    // 这种行是**非法 D2**，整份文档直接编译不过。状态机放在 `d2syntax`，与
    // `formatter` / `lint` / `outline` 共用一份，免得再加语法变体时又漂。
    let mut blocks = crate::d2syntax::BlockStrings::new();
    for (idx, raw) in body.lines().enumerate() {
        // 块字符串：内容行整行跳过；开块那一行只留声明部分（`x: |md` → `x:`）
        let step = blocks.step(raw);
        if matches!(step, crate::d2syntax::BlockLine::Content) {
            continue;
        }
        let decl_buf;
        let line: &str = if matches!(step, crate::d2syntax::BlockLine::Open) {
            decl_buf = crate::d2syntax::block_string_decl(raw);
            decl_buf.trim()
        } else {
            raw.trim()
        };
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "}" {
            if def_depth > 0 && groups.len() == def_depth {
                def_depth = 0;
            }
            groups.pop();
            continue;
        }
        if line.ends_with('{') {
            // `组名: {` / `组名 {` / `组名: "标签" {` → 这是一个容器。
            //
            // 只取**第一个引号外的冒号**左边当 id：转出来的容器是
            // `accessLayer: "接入层" {`，旧实现把整段 ``accessLayer: "接入层"``
            // 当成组名，写回就成了 `"accessLayer: \"接入层".lb.style.fill`
            // —— 一个不存在的节点路径，D2 编译直接失败。
            let head = line.trim_end_matches('{').trim();
            let name = d2_block_head_key(head);
            // 保留字块（`classes` / `vars` / `layers` / `scenarios` / `steps` / `style` …）
            // 里面全是属性或子图定义，不是图里的节点（审计 2026-12-07 CC-3）。
            // 与 outline / scope 共用 `d2syntax::is_keyword` 这一份真源，免得两处口径漂。
            let is_def = crate::d2syntax::is_keyword(&name);
            if !name.is_empty() {
                groups.push(name);
                if is_def && def_depth == 0 {
                    def_depth = groups.len();
                }
            }
            continue;
        }
        if def_depth > 0 && groups.len() >= def_depth {
            // 记下"这个类真的有颜色"：`classes: { gov: { style: { fill: … } } }`
            if (line.starts_with("fill:") || line.starts_with("stroke:"))
                && groups.first().map(|g| g == "classes").unwrap_or(false)
                && groups.len() >= 2
            {
                colored_classes.insert(groups[1].clone());
            }
            continue; // 定义块里的属性行
        }
        // 只认 `左: 右` 这一种形态；没有冒号的行（`a -> b`）只登记端点。
        // 切**第一个引号外的冒号**（审计 2026-12-07 CC-8）：`"a:b": x` 的冒号在引号里，
        // 裸 split_once 会把它切成节点 `a`，真节点 `"a:b"` 一个都没上色。
        let (lhs, rhs) = match crate::d2syntax::first_unquoted(line, ':') {
            Some(pos) => (line[..pos].trim(), line[pos + 1..].trim()),
            None => {
                let (path, ops) = split_d2_connection(line);
                d2_record_path(&mut out, &mut idx_of, &mut edges, &path, &ops, (idx + 1) as u32, &groups);
                continue;
            }
        };
        // 逐条边的样式：`(a -> b).style.stroke: …`（用户手写或我们生成的形态）
        // 这类行只用来登记节点；边本身已经在声明行记过，重复记会造成索引错位。
        if let Some(inner) = lhs.strip_prefix('(').and_then(|r| r.split(')').next()) {
            let (path, _) = split_d2_connection(inner);
            d2_record_path(&mut out, &mut idx_of, &mut edges, &path, &[], (idx + 1) as u32, &groups);
            continue;
        }
        const D2_PROPS: [&str; 20] = [
            "shape", "label", "class", "style", "icon", "near", "direction", "tooltip", "link",
            "fill", "stroke", "font-color", "font-size", "stroke-width", "stroke-dash",
            "border-radius", "bold", "italic", "opacity", "shadow",
        ];
        if D2_PROPS.contains(&lhs) || D2_PROPS.iter().any(|p| lhs.starts_with(&format!("{p}.")) && !lhs.contains('.')) {
            continue;
        }
        if crate::d2syntax::is_edge(lhs) {
            // 边：两端都是节点，冒号右边是**边标签**，别当成节点标签
            let (path, ops) = split_d2_connection(lhs);
            d2_record_path(&mut out, &mut idx_of, &mut edges, &path, &ops, (idx + 1) as u32, &groups);
            continue;
        }
        // 属性行：`a.b.style.fill: "#fff"`
        if let Some((path, key)) = split_d2_attr(lhs) {
            let i = d2_touch(&mut out, &mut idx_of, &path, (idx + 1) as u32, &groups);
            match key.as_str() {
                "shape" => out[i].shape = Some(rhs.trim_matches('"').to_string()),
                "label" => out[i].label = Some(rhs.trim_matches('"').to_string()),
                "class" => {
                    let r = rhs.trim().trim_matches('"');
                    let r = r.strip_prefix(ROLE_PREFIX).unwrap_or(r);
                    if let Some(known) = ROLES.iter().copied().find(|k| *k == r) {
                        out[i].role = Some(known);
                    }
                }
                "style.fill" => out[i].has_fill = true,
                _ => {}
            }
            continue;
        }
        // 顶层指令不是节点（`direction: right` / `vars: {...}` / `title: …`）
        const DIRECTIVES: [&str; 7] =
            ["direction", "vars", "style", "classes", "title", "near", "label"];
        if DIRECTIVES.contains(&lhs) {
            continue;
        }
        // 纯声明：`a: 标签` / `a: "标签" {class: gov}`
        let i = d2_touch(&mut out, &mut idx_of, lhs, (idx + 1) as u32, &groups);
        let (label_part, attrs) = split_d2_inline_attrs(rhs);
        if !label_part.is_empty() {
            out[i].label = Some(label_part.trim_matches('"').to_string());
        }
        for (k, v) in attrs {
            let v = v.trim().trim_matches('"');
            match k.as_str() {
                "class" => {
                    out[i].class = Some(v.to_string());
                    let r = v.strip_prefix(ROLE_PREFIX).unwrap_or(v);
                    if let Some(known) = ROLES.iter().copied().find(|k| *k == r) {
                        out[i].role = Some(known);
                    }
                }
                "shape" => out[i].shape = Some(v.to_string()),
                "style.fill" | "fill" => out[i].has_fill = true,
                _ => {}
            }
        }
    }
    // 类里有颜色的节点算"已有颜色"（用户手写配色，OnlyUncolored 要跳过）
    for n in out.iter_mut() {
        if let Some(c) = &n.class {
            if colored_classes.contains(c) {
                n.has_fill = true;
            }
        }
    }
    D2Scan { nodes: out, edges }
}

/// 拆分 D2 的连接表达式，**保留每一段的运算符**（`->` / `--` / `<-` / `<->`）。
///
/// 旧实现只按 `->` / `--` 切分，运算符在写回时统一成了 `->`：
/// - 带标签的 `a -> b: "msg"` 写成 `(a -> b)`，D2 会把它当成**另一条无标签边**
///   ⇒ 画面上一条箭头变成两条；
/// - `a -- b` 写成 `(a -> b)` 则直接语法错。
///
/// `<->` 的引用形态在 D2 里不稳定（实测 `(a <-> b)[0]` 会多画），调用方跳过它。
fn split_d2_connection(text: &str) -> (Vec<String>, Vec<&'static str>) {
    const OPS: [&str; 4] = ["<->", "->", "<-", "--"];
    let mut segs: Vec<String> = Vec::new();
    let mut ops: Vec<&'static str> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    // 引号内的 `->` / `--` 是 id 的一部分，不是连接符（审计 2026-12-07 CC-8）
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
        if let Some(op) = OPS.iter().find(|op| text[i..].starts_with(**op)).copied() {
            let seg = crate::d2syntax::strip_one_quote_pair(text[start..i].trim()).to_string();
            if !seg.is_empty() {
                segs.push(seg);
            }
            ops.push(op);
            i += op.len();
            start = i;
            continue;
        }
        i += c.len_utf8();
    }
    let tail = crate::d2syntax::strip_one_quote_pair(text[start..].trim()).to_string();
    if !tail.is_empty() {
        segs.push(tail);
    }
    (segs, ops)
}

/// `a.b.style.fill` → (`a.b`, `style.fill`)；`a.b`（普通节点路径）→ None。
/// 拆出 D2 的行内属性块：`"标签" {class: gov, shape: cylinder}` → ("\"标签\"", [("class","gov"), …])
///
/// 不拆的话，`class: gov` 会被当成标签文本的一部分，角色/颜色全都推断错。
fn split_d2_inline_attrs(rhs: &str) -> (String, Vec<(String, String)>) {
    let rhs = rhs.trim();
    let Some(open) = rhs.find('{') else {
        return (rhs.to_string(), Vec::new());
    };
    if !rhs.ends_with('}') {
        return (rhs.to_string(), Vec::new());
    }
    let label = rhs[..open].trim().to_string();
    let inner = &rhs[open + 1..rhs.len() - 1];
    let mut attrs = Vec::new();
    for part in inner.split(',') {
        if let Some((k, v)) = part.split_once(':') {
            attrs.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    (label, attrs)
}

fn split_d2_attr(lhs: &str) -> Option<(String, String)> {
    let (path, key) = lhs.rsplit_once('.')?;
    const ATTRS: [&str; 6] = ["shape", "label", "class", "style", "icon", "link"];
    if ATTRS.contains(&key) || key.starts_with("style.") || matches!(key, "fill" | "stroke" | "font-color") {
        if key == "fill" || key == "stroke" || key == "font-color" {
            // `a.style.fill` 才会被 rsplit 成 (`a.style`, `fill`) —— 补回 style. 前缀
            return Some((path.trim_end_matches(".style").to_string(), format!("style.{key}")));
        }
        return Some((path.to_string(), key.to_string()));
    }
    None
}

fn apply_d2(
    body: &str,
    seed: &Seed,
    dark: bool,
    edges: bool,
    mode: PaletteMode,
) -> Result<PaletteApplyRes, String> {
    // 同上面两个格式：先剥块再扫描（自己写的 `a.style.fill` / `(a -> b).style.stroke` 不算"用户已有"）
    let (base, _) = strip_block(body, "# dgm-palette:begin", "# dgm-palette:end");
    let scan = d2_nodes(&base);
    let nodes = &scan.nodes;
    if nodes.is_empty() {
        return Ok(PaletteApplyRes { body: body.to_string(), changed: false, applied: 0, skipped: 0, styles_removed: 0 });
    }
    let items = nodes.iter().map(|n| {
        let explicit = n
            .role
            .or_else(|| n.shape.as_deref().and_then(role_from_d2_shape));
        (
            n.id.clone(),
            explicit,
            n.has_fill,
            n.label.clone(),
            None,
            n.group.clone(),
        )
    });
    let (by_slot, skipped, group_count) = plan(items, mode, &[]);

    // 引用名查表（审计 2026-11-03 H-10）：样式必须写在 `path` 上。
    // 写在裸 id 上，D2 会在**顶层**造一个同名新节点 —— 容器里的真节点一个都没上色，
    // 图上还凭空多出一整套重复节点与重复边；含空格/点号/`#`/`;` 的 id 还会直接把语法写坏
    // （`节点#1.style.fill:` 里 `#` 起注释、`(a; b -> c)` 括号内含分号）。
    // `convert.rs` / `convert_dot.rs` 早就把这条写进注释了，配色这边漏了。
    let path_of: std::collections::HashMap<&str, &str> = nodes
        .iter()
        .map(|n| (n.id.as_str(), n.path.as_str()))
        .collect();

    let mut out = base;
    let mut block = String::from("# dgm-palette:begin id=");
    block.push_str(seed.id);
    block.push_str("（Diagramon 自动配色 · ");
    block.push_str(seed.zh);
    block.push_str(if dark { " · 暗色" } else { " · 亮色" });
    block.push_str("）\n");
    let mut applied = 0usize;
    let groups = group_count.max(1);
    for (slot, ids) in &by_slot {
        let (fill, stroke, text) = slot_swatch(seed, slot, dark, groups);
        for id in ids {
            let Some(path) = path_of.get(id.as_str()) else {
                continue;
            };
            applied += 1;
            block.push_str(&format!("{path}.style.fill: \"{fill}\"\n"));
            block.push_str(&format!("{path}.style.stroke: \"{stroke}\"\n"));
            block.push_str(&format!("{path}.style.font-color: \"{text}\"\n"));
        }
    }
    // 连线：D2 没有"全局边样式"，只能逐条写。
    //
    // 引用必须带 **运算符 + 同端点边里的下标**：`(a -> b)[0].style.stroke`。
    // 只写 `(a -> b)` 对带标签的边（`a -> b: "msg"`）会被 D2 当成另一条无标签边，
    // 画面上就是"一根箭头变两根"；`--` 还会直接语法错。下标按文档顺序生成，
    // 重跑同序，所以幂等。`<->` 的引用形态在 D2 里不稳定（实测会多画），跳过不改线色。
    if edges {
        let line = edge_swatch(seed, dark);
        let mut seen: std::collections::HashMap<(String, String, &'static str), usize> =
            std::collections::HashMap::new();
        for e in &scan.edges {
            if !matches!(e.op, "->" | "--" | "<-") {
                continue;
            }
            let idx = seen
                .entry((e.from.clone(), e.to.clone(), e.op))
                .or_insert(0);
            block.push_str(&format!(
                "({} {} {})[{}].style.stroke: \"{}\"\n",
                e.from, e.op, e.to, idx, line
            ));
            *idx += 1;
        }
    }
    block.push_str("# dgm-palette:end\n");
    if applied == 0 {
        return Ok(PaletteApplyRes { body: body.to_string(), changed: false, applied: 0, skipped, styles_removed: 0 });
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&block);
    Ok(PaletteApplyRes { changed: out != body, body: out, applied, skipped, styles_removed: 0 })
}

/* ---------------- drawio / Excalidraw（画布型） ----------------
 *
 * 画布型和三个文本格式的关键差别：没有可往返的注释块。原色与色系必须**存进文件本身**：
 *   drawio     → 每个 cell 的 style 里加 `dgmPalette` / `dgmOrig*`（实测 drawio 导出保留未知键）
 *   Excalidraw → 每个 element 的 `customData` 里加 `dgmPalette` / `dgmOriginal`（实测保留）
 * 于是"换色 / 清除 / 保留手写颜色"都能做，不需要在应用侧另存一份影子状态。
 */

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';') else {
            out.push_str(rest);
            return out;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => out.push(c),
            None => out.push_str(&rest[..=end]),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

fn xml_escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `<mxCell ...>` 的结束 `>`（引号里的 `>` 不算）。
fn xml_tag_end(src: &str, start: usize) -> Option<usize> {
    let b = src.as_bytes();
    let mut i = start;
    let mut quote = 0u8;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// 标签里某个属性的**值字符区间**（不含引号）。
fn attr_span(tag: &str, name: &str) -> Option<(usize, usize)> {
    let b = tag.as_bytes();
    let mut i = 1usize;
    while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' && b[i] != b'/' {
        i += 1;
    }
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] == b'>' || (b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'>') {
            break;
        }
        let ks = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'>' {
            i += 1;
        }
        let key = &tag[ks..i];
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                if key == name {
                    return Some((vs, i));
                }
                i += 1;
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                    i += 1;
                }
                if key == name {
                    return Some((vs, i));
                }
            }
        }
    }
    None
}

fn attr_string(tag: &str, name: &str) -> Option<String> {
    attr_span(tag, name).map(|(a, b)| xml_unescape(&tag[a..b]))
}

/// 替换/插入属性；返回新的标签字符串。
fn set_attr(tag: &str, name: &str, value: &str) -> String {
    let mut out = tag.to_string();
    if let Some((a, b)) = attr_span(tag, name) {
        out.replace_range(a..b, &xml_escape_attr(value));
    } else {
        let at = if out.ends_with("/>") { out.len() - 2 } else { out.len().saturating_sub(1) };
        out.insert_str(at, &format!(" {name}=\"{}\"", xml_escape_attr(value)));
    }
    out
}

fn style_entries(style: &str) -> Vec<(String, Option<String>)> {
    style
        .split(';')
        .filter_map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            Some(match part.split_once('=') {
                Some((k, v)) => (k.trim().to_string(), Some(v.trim().to_string())),
                None => (part.to_string(), None),
            })
        })
        .collect()
}

fn style_get<'a>(entries: &'a [(String, Option<String>)], key: &str) -> Option<&'a str> {
    entries.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.as_deref())
}

fn style_set(entries: &mut Vec<(String, Option<String>)>, key: &str, value: Option<&str>) {
    if let Some((_, v)) = entries.iter_mut().find(|(k, _)| k == key) {
        *v = value.map(str::to_string);
        return;
    }
    entries.push((key.to_string(), value.map(str::to_string)));
}

fn style_remove(entries: &mut Vec<(String, Option<String>)>, key: &str) {
    entries.retain(|(k, _)| k != key);
}

fn style_join(entries: &[(String, Option<String>)]) -> String {
    let body: Vec<String> = entries
        .iter()
        .map(|(k, v)| match v {
            Some(v) => format!("{k}={v}"),
            None => k.clone(),
        })
        .collect();
    if body.is_empty() {
        String::new()
    } else {
        format!("{};", body.join(";"))
    }
}

fn plain_text(value: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in xml_unescape(value).chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Clone)]
struct DrawioCell {
    start: usize,
    end: usize,
    id: String,
    style: String,
    value: String,
    parent: String,
    vertex: bool,
    edge: bool,
}

fn drawio_cells(body: &str) -> Vec<DrawioCell> {
    // `<UserObject label="…" id="…">` 包裹的 cell：标签在 UserObject 上。
    let mut labels: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut i = 0usize;
    while let Some(p) = body[i..].find("<UserObject") {
        let s = i + p;
        let Some(e) = xml_tag_end(body, s) else { break };
        let tag = &body[s..=e];
        if let (Some(id), Some(label)) = (attr_string(tag, "id"), attr_string(tag, "label")) {
            labels.insert(id, plain_text(&label));
        }
        i = e + 1;
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(p) = body[i..].find("<mxCell") {
        let s = i + p;
        let Some(e) = xml_tag_end(body, s) else { break };
        let tag = &body[s..=e];
        let id = attr_string(tag, "id").unwrap_or_default();
        let mut value = attr_string(tag, "value").unwrap_or_default();
        if value.is_empty() {
            value = labels.get(&id).cloned().unwrap_or_default();
        }
        out.push(DrawioCell {
            start: s,
            end: e + 1,
            id,
            style: attr_string(tag, "style").unwrap_or_default(),
            value: plain_text(&value),
            parent: attr_string(tag, "parent").unwrap_or_default(),
            vertex: attr_string(tag, "vertex").as_deref() == Some("1"),
            edge: attr_string(tag, "edge").as_deref() == Some("1"),
        });
        i = e + 1;
    }
    out
}

fn drawio_role(cell: &DrawioCell) -> Option<&'static str> {
    let e = style_entries(&cell.style);
    let flag = |k: &str| e.iter().any(|(key, v)| key == k && v.as_deref() != Some("0"));
    let shape = style_get(&e, "shape").unwrap_or("");
    if flag("rhombus") || shape.contains("rhombus") {
        return Some("decide");
    }
    if flag("ellipse") || shape == "ellipse" || shape == "doubleEllipse" {
        return Some("entry");
    }
    if shape.contains("cylinder") || shape.contains("database") || flag("cylinder") {
        return Some("data");
    }
    if shape.contains("cloud") || flag("cloud") {
        return Some("ext");
    }
    if shape.contains("note") || flag("note") {
        return Some("note");
    }
    role_from_label(&cell.value)
}

/// drawio / Mermaid 导入器写出的**主题默认色**不算"用户已有颜色"。
/// 转换后的节点常见 `fillColor=light-dark(#ECECFF,#1f2020)` —— 这是主题色，
/// 不认它，配色会把整张转换图当成"全都手写过颜色"而跳过。
fn drawio_default_color(v: &str) -> bool {
    let v = v.trim().to_ascii_lowercase();
    v.is_empty()
        || v == "none"
        || v == "transparent"
        || v == "#ffffff"
        || v == "#000000"
        || v.starts_with("light-dark(")
}

fn drawio_colored(e: &[(String, Option<String>)]) -> bool {
    ["fillColor", "strokeColor"]
        .iter()
        .filter_map(|key| style_get(e, key))
        .any(|v| !drawio_default_color(v))
}

fn restore_style_key(e: &mut Vec<(String, Option<String>)>, key: &str, orig: &str) {
    let value = style_get(e, orig).map(str::to_string);
    if let Some(v) = value {
        if v == "-" {
            style_remove(e, key);
        } else {
            style_set(e, key, Some(&v));
        }
    }
}

fn unchanged(body: &str) -> PaletteApplyRes {
    PaletteApplyRes {
        body: body.to_string(),
        changed: false,
        applied: 0,
        skipped: 0,
        styles_removed: 0,
    }
}

/// 最近的容器祖先（group / swimlane / container）。普通节点父级是根 `1`，不算分组。
fn drawio_group(
    cell: &DrawioCell,
    by_id: &std::collections::HashMap<&str, &DrawioCell>,
    with_children: &std::collections::HashSet<&str>,
) -> Option<String> {
    let mut parent = cell.parent.as_str();
    let mut guard = 0;
    while !parent.is_empty() && parent != "0" && parent != "1" && guard < 32 {
        let Some(p) = by_id.get(parent) else { break };
        let e = style_entries(&p.style);
        let flag = |k: &str| {
            e.iter()
                .any(|(key, v)| key == k && v.as_deref() != Some("0"))
        };
        let shape = style_get(&e, "shape").unwrap_or("");
        // `with_children` 是 Mermaid→drawio 导入器画出的 subgraph 框：它是普通矩形
        // （没有 swimlane/container 标记），但子节点挂在它下面，层级就是它的容器语义。
        if with_children.contains(p.id.as_str())
            || flag("group")
            || flag("swimlane")
            || shape.contains("swimlane")
            || shape.contains("container")
        {
            return Some(parent.to_string());
        }
        parent = p.parent.as_str();
        guard += 1;
    }
    None
}

/// drawio 里真正画出来的"框"（swimlane / container）。它不是语义节点：
/// 框要和框里的节点同色相，但必须明显更浅，否则内层节点会溶进框的背景里
/// （和 mermaid subgraph 用 `frame_swatch` 是同一个理由）。
fn drawio_frame(cell: &DrawioCell, with_children: &std::collections::HashSet<&str>) -> bool {
    if with_children.contains(cell.id.as_str()) {
        // Mermaid→drawio 的 subgraph 框是没有 swimlane/container 标记的普通矩形，
        // 只能靠"它有子节点"认出来。
        return true;
    }
    let e = style_entries(&cell.style);
    let flag = |k: &str| {
        e.iter()
            .any(|(key, v)| key == k && v.as_deref() != Some("0"))
    };
    let shape = style_get(&e, "shape").unwrap_or("");
    flag("swimlane")
        || flag("container")
        || shape.contains("swimlane")
        || shape.contains("container")
}

fn set_cell_colors(
    e: &mut Vec<(String, Option<String>)>,
    fill: &str,
    stroke: &str,
    text: &str,
    palette: &str,
) {
    for (key, orig) in [
        ("fillColor", "dgmOrigFillColor"),
        ("strokeColor", "dgmOrigStrokeColor"),
        ("fontColor", "dgmOrigFontColor"),
    ] {
        if style_get(e, orig).is_none() {
            let cur = style_get(e, key).unwrap_or("-").to_string();
            style_set(e, orig, Some(&cur));
        }
    }
    style_set(e, "fillColor", Some(fill));
    style_set(e, "strokeColor", Some(stroke));
    style_set(e, "fontColor", Some(text));
    style_set(e, "dgmPalette", Some(palette));
}

fn apply_drawio(
    body: &str,
    seed: &Seed,
    dark: bool,
    edges: bool,
    mode: PaletteMode,
) -> Result<PaletteApplyRes, String> {
    let cells = drawio_cells(body);
    if cells.is_empty() {
        return Ok(unchanged(body));
    }
    let by_id: std::collections::HashMap<&str, &DrawioCell> =
        cells.iter().map(|c| (c.id.as_str(), c)).collect();
    let with_children: std::collections::HashSet<&str> = cells
        .iter()
        .filter(|c| c.vertex && !c.edge && c.parent != "0" && c.parent != "1")
        .map(|c| c.parent.as_str())
        .collect();
    let mut items = Vec::new();
    let mut frames: Vec<&DrawioCell> = Vec::new();
    let mut skipped = 0usize;
    for cell in &cells {
        if !cell.vertex || cell.edge || cell.id == "0" || cell.id == "1" {
            continue;
        }
        let e = style_entries(&cell.style);
        if e.iter().any(|(k, _)| k == "group") {
            continue; // 容器自己不是节点；子节点按容器分组上色
        }
        if drawio_frame(cell, &with_children) {
            // 框本身不参与节点槽位：它用更浅的 frame_swatch，否则会和框内节点一个颜色。
            frames.push(cell);
            continue;
        }
        let ours = style_get(&e, "dgmPalette").is_some();
        let colored = !ours && drawio_colored(&e);
        // 画布没有"显式角色声明"；OnlyUncolored 的跳过必须在这里做，
        // 不能交给 plan —— 它看到 label 推断出的 role 就不跳了。
        if mode == PaletteMode::OnlyUncolored && colored {
            skipped += 1;
            continue;
        }
        items.push((
            cell.id.clone(),
            drawio_role(cell),
            colored,
            Some(cell.value.clone()),
            None,
            drawio_group(cell, &by_id, &with_children),
        ));
    }
    // plan 的分组编号按 items 首次出现顺序生成；这里先照同一顺序建一份索引，
    // 让 frame 能取到框内节点用的那个 gN（同一个色相，只降填充亮度）。
    let mut frame_idx: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (_, _, _, _, _, group) in &items {
        if let Some(g) = group {
            let n = frame_idx.len();
            frame_idx.entry(g.clone()).or_insert(n);
        }
    }
    let mut frame_count = frame_idx.len();
    for frame in &frames {
        if !frame_idx.contains_key(&frame.id) {
            frame_idx.insert(frame.id.clone(), frame_count);
            frame_count += 1;
        }
    }
    let (by_slot, _, group_count) = plan(items, PaletteMode::All, &[]);
    let mut slot_of: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for (slot, ids) in &by_slot {
        for id in ids {
            slot_of.insert(id.as_str(), slot.as_str());
        }
    }

    let mut applied = 0usize;
    let mut reps: Vec<(usize, usize, String)> = Vec::new();
    for cell in &cells {
        let mut e = style_entries(&cell.style);
        // group 是结构壳，不是可见框；它恰好“有子节点”，不能在下面的 frame 分支里被上色。
        if !cell.edge && e.iter().any(|(k, _)| k == "group") {
            continue;
        }
        let mut changed = false;
        if drawio_frame(cell, &with_children) {
            let ours = style_get(&e, "dgmPalette").is_some();
            let colored = !ours && drawio_colored(&e);
            if mode == PaletteMode::OnlyUncolored && colored {
                skipped += 1;
            } else {
                let idx = frame_idx.get(&cell.id).copied().unwrap_or(0);
                let (fill, stroke, text) =
                    frame_swatch(seed, idx, frame_count.max(group_count).max(1), dark);
                set_cell_colors(&mut e, &fill, &stroke, &text, seed.id);
                applied += 1;
                changed = true;
            }
        } else if let Some(slot) = slot_of.get(cell.id.as_str()) {
            let (fill, stroke, text) = slot_swatch(seed, slot, dark, group_count.max(1));
            set_cell_colors(&mut e, &fill, &stroke, &text, seed.id);
            applied += 1;
            changed = true;
        }
        if cell.edge {
            let ours = style_get(&e, "dgmPalette").is_some();
            if edges {
                if !(mode == PaletteMode::OnlyUncolored && drawio_colored(&e) && !ours) {
                    let line = edge_swatch(seed, dark);
                    if style_get(&e, "dgmOrigStrokeColor").is_none() {
                        let cur = style_get(&e, "strokeColor").unwrap_or("-").to_string();
                        style_set(&mut e, "dgmOrigStrokeColor", Some(&cur));
                    }
                    style_set(&mut e, "strokeColor", Some(&line));
                    style_set(&mut e, "dgmPalette", Some(seed.id));
                    changed = true;
                }
            } else if ours {
                restore_style_key(&mut e, "strokeColor", "dgmOrigStrokeColor");
                style_remove(&mut e, "dgmOrigStrokeColor");
                style_remove(&mut e, "dgmPalette");
                changed = true;
            }
        }
        if changed {
            let tag = set_attr(&body[cell.start..cell.end], "style", &style_join(&e));
            reps.push((cell.start, cell.end, tag));
        }
    }
    if reps.is_empty() {
        return Ok(PaletteApplyRes { body: body.to_string(), changed: false, applied, skipped, styles_removed: 0 });
    }
    let mut out = body.to_string();
    for (s, e, tag) in reps.iter().rev() {
        out.replace_range(*s..*e, tag);
    }
    Ok(PaletteApplyRes { changed: out != body, body: out, applied, skipped, styles_removed: 0 })
}

fn clear_drawio(body: &str) -> PaletteApplyRes {
    let cells = drawio_cells(body);
    let mut reps = Vec::new();
    for cell in &cells {
        let mut e = style_entries(&cell.style);
        if !e.iter().any(|(k, _)| k == "dgmPalette" || k.starts_with("dgmOrig")) {
            continue;
        }
        restore_style_key(&mut e, "fillColor", "dgmOrigFillColor");
        restore_style_key(&mut e, "strokeColor", "dgmOrigStrokeColor");
        restore_style_key(&mut e, "fontColor", "dgmOrigFontColor");
        e.retain(|(k, _)| k != "dgmPalette" && !k.starts_with("dgmOrig"));
        let tag = set_attr(&body[cell.start..cell.end], "style", &style_join(&e));
        reps.push((cell.start, cell.end, tag));
    }
    if reps.is_empty() {
        return unchanged(body);
    }
    let mut out = body.to_string();
    for (s, e, tag) in reps.iter().rev() {
        out.replace_range(*s..*e, tag);
    }
    PaletteApplyRes { changed: out != body, body: out, applied: 0, skipped: 0, styles_removed: 0 }
}

fn drawio_block_palette(body: &str) -> Option<String> {
    for cell in drawio_cells(body) {
        let e = style_entries(&cell.style);
        if let Some(id) = style_get(&e, "dgmPalette") {
            if is_known(id) {
                return Some(id.to_string());
            }
        }
    }
    None
}

/* ---------------- Excalidraw ---------------- */

#[derive(Clone, Copy, PartialEq)]
enum ExKind {
    Shape,
    Text,
    Edge,
    Skip,
}

#[derive(Clone)]
struct ExInfo {
    id: String,
    kind: ExKind,
    role: Option<&'static str>,
    colored: bool,
    label: Option<String>,
    container: Option<String>,
    group: Option<String>,
}

fn ex_kind(t: &str) -> ExKind {
    match t {
        "rectangle" | "ellipse" | "diamond" => ExKind::Shape,
        "text" => ExKind::Text,
        "arrow" | "line" => ExKind::Edge,
        _ => ExKind::Skip,
    }
}

fn ex_default_color(v: &str) -> bool {
    matches!(v, "" | "#1e1e1e" | "#000000" | "transparent")
}

fn ex_colored(el: &serde_json::Value, kind: ExKind) -> bool {
    if el.get("customData").and_then(|c| c.get("dgmPalette")).is_some() {
        return false;
    }
    match kind {
        ExKind::Shape => {
            let bg = el.get("backgroundColor").and_then(|v| v.as_str()).unwrap_or("");
            let stroke = el.get("strokeColor").and_then(|v| v.as_str()).unwrap_or("");
            !matches!(bg, "" | "transparent") || !ex_default_color(stroke)
        }
        ExKind::Text | ExKind::Edge => {
            let stroke = el.get("strokeColor").and_then(|v| v.as_str()).unwrap_or("");
            !ex_default_color(stroke)
        }
        ExKind::Skip => false,
    }
}

fn ex_role(kind: &str, label: Option<&str>) -> Option<&'static str> {
    match kind {
        "ellipse" => Some("entry"),
        "diamond" => Some("decide"),
        _ => label.and_then(role_from_label),
    }
}

fn ex_marker(el: &mut serde_json::Value, palette: &str, originals: &[(&str, &str)]) {
    let Some(obj) = el.as_object_mut() else { return };
    let cd = obj.entry("customData").or_insert_with(|| serde_json::json!({}));
    if !cd.is_object() {
        *cd = serde_json::json!({});
    }
    let Some(c) = cd.as_object_mut() else { return };
    if !c.contains_key("dgmPalette") {
        let mut orig = serde_json::Map::new();
        for (k, v) in originals {
            orig.insert((*k).to_string(), serde_json::json!(v));
        }
        c.insert("dgmOriginal".to_string(), serde_json::Value::Object(orig));
    }
    c.insert("dgmPalette".to_string(), serde_json::json!(palette));
}

fn ex_bump(el: &mut serde_json::Value) {
    if let Some(obj) = el.as_object_mut() {
        if let Some(v) = obj.get("version").and_then(|v| v.as_u64()) {
            obj.insert("version".to_string(), serde_json::json!(v + 1));
        }
        if let Some(v) = obj.get("versionNonce").and_then(|v| v.as_u64()) {
            obj.insert("versionNonce".to_string(), serde_json::json!(v + 1));
        }
    }
}

fn ex_has_marker(el: &serde_json::Value) -> bool {
    el.get("customData").and_then(|c| c.get("dgmPalette")).is_some()
}

fn apply_excalidraw(
    body: &str,
    seed: &Seed,
    dark: bool,
    edges: bool,
    mode: PaletteMode,
) -> Result<PaletteApplyRes, String> {
    let mut root: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| format!("不是合法的 Excalidraw 场景 JSON：{e}"))?;
    let elements = root
        .get_mut("elements")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(|| "Excalidraw 场景缺少 elements 数组".to_string())?;

    // 先收集绑定文本（shape / arrow 的标签在独立 text 元素里，靠 containerId 关联）
    let mut bound: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for el in elements.iter() {
        if el.get("isDeleted").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        if el.get("type").and_then(|v| v.as_str()) == Some("text") {
            if let Some(cid) = el.get("containerId").and_then(|v| v.as_str()) {
                if let Some(t) = el.get("text").and_then(|v| v.as_str()) {
                    bound.insert(cid.to_string(), t.to_string());
                }
            }
        }
    }

    let mut infos: Vec<ExInfo> = Vec::new();
    for el in elements.iter() {
        let id = el.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let t = el.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let kind = ex_kind(t);
        if kind == ExKind::Skip || id.is_empty() || el.get("isDeleted").and_then(|v| v.as_bool()).unwrap_or(false) {
            infos.push(ExInfo { id, kind: ExKind::Skip, role: None, colored: false, label: None, container: None, group: None });
            continue;
        }
        let container = el.get("containerId").and_then(|v| v.as_str()).map(str::to_string);
        let group = el
            .get("groupIds")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                el.get("frameId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
        let label = match kind {
            ExKind::Shape => bound.get(&id).cloned(),
            ExKind::Text => el.get("text").and_then(|v| v.as_str()).map(str::to_string),
            _ => None,
        };
        // 只有**真的从形状/标签推断出来**的角色才算 explicit；
        // 默认 main 交给 `plan` 补 —— 否则 OnlyUncolored 会把手写颜色的元素当成
        // "已有显式角色"而不跳过。
        let role = match kind {
            ExKind::Shape => ex_role(t, label.as_deref()),
            ExKind::Text => None,
            _ => None,
        };
        infos.push(ExInfo {
            id,
            kind,
            role,
            colored: ex_colored(el, kind),
            label,
            container,
            group,
        });
    }

    // 文本继承容器的角色（绑定文本）；自由文本按标签/note。
    let shape_role: std::collections::HashMap<String, &'static str> = infos
        .iter()
        .filter(|i| i.kind == ExKind::Shape)
        .filter_map(|i| i.role.map(|r| (i.id.clone(), r)))
        .collect();
    for info in infos.iter_mut() {
        if info.kind == ExKind::Text {
            let from_container = info.container.as_ref().and_then(|c| shape_role.get(c).copied());
            info.role = from_container.or_else(|| info.label.as_deref().and_then(role_from_label));
        }
    }

    // 没有分组信息的画布：用**矩形包含关系**补出"外层容器"这一层。
    // 否则外层大框与内部所有节点都落到 main，配色后一片同色。
    let boxes: Vec<(usize, f64, f64, f64, f64)> = elements
        .iter()
        .enumerate()
        .filter_map(|(i, el)| {
            if infos[i].kind != ExKind::Shape || el.get("type").and_then(|v| v.as_str()) != Some("rectangle") {
                return None;
            }
            let x = el.get("x")?.as_f64()?;
            let y = el.get("y")?.as_f64()?;
            let w = el.get("width")?.as_f64()?;
            let h = el.get("height")?.as_f64()?;
            (w > 0.0 && h > 0.0).then_some((i, x, y, w, h))
        })
        .collect();
    let ids: Vec<String> = infos.iter().map(|i| i.id.clone()).collect();
    for (i, info) in infos.iter_mut().enumerate() {
        if info.kind != ExKind::Shape {
            continue;
        }
        let Some(&(_, x, y, w, h)) = boxes.iter().find(|b| b.0 == i) else { continue };
        let area = w * h;
        let mut best: Option<(f64, String)> = None;
        for &(j, bx, by, bw, bh) in &boxes {
            if j == i {
                continue;
            }
            let b_area = bw * bh;
            if b_area <= area * 1.2 {
                continue;
            }
            if bx - 1.0 <= x && by - 1.0 <= y && bx + bw + 1.0 >= x + w && by + bh + 1.0 >= y + h {
                let entry = (b_area, ids[j].clone());
                if best.as_ref().map_or(true, |(a, _)| b_area < *a) {
                    best = Some(entry);
                }
            }
        }
        if let Some((_, gid)) = best {
            info.group = Some(gid);
        }
    }

    let mut items = Vec::new();
    let mut skipped = 0usize;
    for info in &infos {
        if info.kind == ExKind::Shape || (info.kind == ExKind::Text && info.container.is_none()) {
            if mode == PaletteMode::OnlyUncolored && info.colored {
                skipped += 1;
                continue;
            }
            items.push((
                info.id.clone(),
                info.role,
                info.colored,
                info.label.clone(),
                None,
                info.group.clone(),
            ));
        }
    }
    let (by_slot, _, group_count) = plan(items, PaletteMode::All, &[]);
    let mut slot_of: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for (slot, ids) in &by_slot {
        for id in ids {
            slot_of.insert(id.as_str(), slot.as_str());
        }
    }

    let mut applied = 0usize;
    let mut changed = false;
    for (el, info) in elements.iter_mut().zip(infos.iter()) {
        if info.kind == ExKind::Skip {
            continue;
        }
        let slot = match info.kind {
            ExKind::Shape | ExKind::Text => {
                if info.kind == ExKind::Text {
                    info.container.as_ref().and_then(|c| slot_of.get(c.as_str()).copied())
                } else {
                    slot_of.get(info.id.as_str()).copied()
                }
            }
            ExKind::Edge => None,
            ExKind::Skip => None,
        };
        if let Some(slot) = slot {
            let (fill, stroke, text) = slot_swatch(seed, slot, dark, group_count.max(1));
            let a = el.get("strokeColor").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let b = el.get("backgroundColor").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let want = if info.kind == ExKind::Text { text.as_str() } else { stroke.as_str() };
            let has = ex_has_marker(el);
            let bg_changed = info.kind == ExKind::Shape && b != fill;
            if has && !bg_changed && a == want {
                continue; // 已是这个色系：不 bump 版本，保证重跑逐字节一致
            }
            let originals: Vec<(&str, &str)> = if info.kind == ExKind::Shape {
                vec![("strokeColor", &a), ("backgroundColor", &b)]
            } else {
                vec![("strokeColor", &a)]
            };
            ex_marker(el, seed.id, &originals);
            if let Some(obj) = el.as_object_mut() {
                if info.kind == ExKind::Shape {
                    obj.insert("backgroundColor".to_string(), serde_json::json!(fill));
                }
                obj.insert("strokeColor".to_string(), serde_json::json!(want));
            }
            ex_bump(el);
            applied += 1;
            changed = true;
            continue;
        }
        if info.kind == ExKind::Edge {
            let ours = ex_has_marker(el);
            if edges {
                if !(mode == PaletteMode::OnlyUncolored && info.colored && !ours) {
                    let a = el.get("strokeColor").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let want = edge_swatch(seed, dark);
                    if ours && a == want {
                        continue;
                    }
                    ex_marker(el, seed.id, &[("strokeColor", &a)]);
                    if let Some(obj) = el.as_object_mut() {
                        obj.insert("strokeColor".to_string(), serde_json::json!(want));
                    }
                    ex_bump(el);
                    changed = true;
                }
            } else if ours {
                if let Some(orig) = el
                    .get("customData")
                    .and_then(|c| c.get("dgmOriginal"))
                    .and_then(|o| o.get("strokeColor"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                {
                    if let Some(obj) = el.as_object_mut() {
                        obj.insert("strokeColor".to_string(), serde_json::json!(orig));
                    }
                    ex_remove_marker(el);
                    ex_bump(el);
                    changed = true;
                }
            }
        }
    }

    if !changed {
        return Ok(PaletteApplyRes { body: body.to_string(), changed: false, applied, skipped, styles_removed: 0 });
    }
    let out = serde_json::to_string(&root).map_err(|e| format!("序列化 Excalidraw 场景失败：{e}"))?;
    Ok(PaletteApplyRes { changed: out != body, body: out, applied, skipped, styles_removed: 0 })
}

fn ex_remove_marker(el: &mut serde_json::Value) {
    if let Some(obj) = el.as_object_mut() {
        if let Some(c) = obj.get_mut("customData").and_then(|c| c.as_object_mut()) {
            c.remove("dgmPalette");
            c.remove("dgmOriginal");
            if c.is_empty() {
                obj.remove("customData");
            }
        }
    }
}

fn clear_excalidraw(body: &str) -> PaletteApplyRes {
    let Ok(mut root) = serde_json::from_str::<serde_json::Value>(body) else {
        return unchanged(body);
    };
    let Some(elements) = root.get_mut("elements").and_then(|v| v.as_array_mut()) else {
        return unchanged(body);
    };
    let mut changed = false;
    for el in elements.iter_mut() {
        let Some(orig) = el.get("customData").and_then(|c| c.get("dgmOriginal")) else {
            continue;
        };
        let orig = orig.clone();
        if let Some(obj) = el.as_object_mut() {
            for key in ["strokeColor", "backgroundColor"] {
                if let Some(v) = orig.get(key).and_then(|v| v.as_str()) {
                    obj.insert(key.to_string(), serde_json::json!(v));
                }
            }
        }
        ex_remove_marker(el);
        ex_bump(el);
        changed = true;
    }
    if !changed {
        return unchanged(body);
    }
    match serde_json::to_string(&root) {
        Ok(out) => PaletteApplyRes { changed: out != body, body: out, applied: 0, skipped: 0, styles_removed: 0 },
        Err(_) => unchanged(body),
    }
}

fn excalidraw_block_palette(body: &str) -> Option<String> {
    let root: serde_json::Value = serde_json::from_str(body).ok()?;
    let elements = root.get("elements")?.as_array()?;
    for el in elements {
        if let Some(id) = el.get("customData").and_then(|c| c.get("dgmPalette")).and_then(|v| v.as_str()) {
            if is_known(id) {
                return Some(id.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 绝大多数用例只关心节点配色：默认"连线跟随"。
    fn paint(
        body: &str,
        format: FormatId,
        palette: &str,
        dark: bool,
        mode: PaletteMode,
    ) -> Result<PaletteApplyRes, String> {
        apply(body, format, palette, dark, true, mode)
    }

    // 色相间隔门禁与实现共用 `MIN_SEP_HUE`（两处各写一个数迟早漂开）。

    fn mermaid_flow() -> String {
        concat!(
            "flowchart TD\n",
            "    A([开始]) --> B[校验请求]\n",
            "    B --> C{是否通过?}\n",
            "    C -- 是 --> D[写库]\n",
            "    C -- 否 --> E[外部网关]\n",
            "    D --> F[结束]\n",
        )
        .to_string()
    }

    #[test]
    fn hsl_ladder_hits_the_expected_corners() {
        assert_eq!(hsl_hex(0.0, 0.0, 1.0), "#ffffff");
        assert_eq!(hsl_hex(0.0, 0.0, 0.0), "#000000");
        assert_eq!(hsl_hex(0.0, 1.0, 0.5), "#ff0000");
        assert_eq!(hsl_hex(120.0, 1.0, 0.5), "#00ff00");
        assert_eq!(hsl_hex(240.0, 1.0, 0.5), "#0000ff");
    }

    #[test]
    fn every_palette_has_six_distinct_roles_in_both_themes() {
        for seed in &SEEDS {
            for dark in [false, true] {
                let mut fills = Vec::new();
                for role in ROLES {
                    let (fill, stroke, text) = swatch(seed, role, dark);
                    assert!(fill.starts_with('#') && fill.len() == 7, "{}/{} fill={fill}", seed.id, role);
                    assert_ne!(fill, stroke, "{}/{} 填充与描边同色", seed.id, role);
                    assert_ne!(fill, text, "{}/{} 填充与文字同色", seed.id, role);
                    fills.push(fill);
                }
                let mut uniq = fills.clone();
                uniq.sort();
                uniq.dedup();
                let want = if seed.sat < NEUTRAL_SAT { 1 } else { ROLES.len() };
                assert!(
                    uniq.len() >= want,
                    "{}（dark={dark}）角色填充色撞了：{fills:?}",
                    seed.id
                );
            }
        }
    }

    #[test]
    fn every_palette_keeps_its_roles_apart() {
        // 这是**加色系的门禁**：任意两个角色（除 note，它靠饱和度而不是色相区分）
        // 必须相隔 MIN_SEP_HUE；中性色系（钨灰）走明度阶梯，单独在下面验。
        for seed in &SEEDS {
            if seed.sat < NEUTRAL_SAT {
                continue;
            }
            let hues = ladder(seed);
            let picked: Vec<(&&str, f32)> = ROLES
                .iter()
                .zip(hues.iter())
                .filter(|(r, _)| **r != "note")
                .map(|(r, h)| (r, *h))
                .collect();
            for (i, (ra, ha)) in picked.iter().enumerate() {
                for (rb, hb) in picked.iter().skip(i + 1) {
                    assert!(
                        hue_dist(*ha, *hb) >= MIN_SEP_HUE - 1.0,
                        "{} 的 {ra}（{ha}）与 {rb}（{hb}）色相分不开",
                        seed.id
                    );
                }
            }
        }
    }

    #[test]
    fn neutral_palette_separates_roles_by_lightness() {
        let seed = find("tungsten").expect("钨灰必须存在");
        assert!(seed.sat < NEUTRAL_SAT);
        for dark in [false, true] {
            let strokes: Vec<String> =
                ROLES.iter().map(|r| swatch(seed, r, dark).1).collect();
            let mut uniq = strokes.clone();
            uniq.sort();
            uniq.dedup();
            assert_eq!(uniq.len(), ROLES.len(), "钨灰的描边必须两两不同：{strokes:?}");
            // 告警仍是彩色 —— 线框风里唯一"会喊"的那个角色
            assert_ne!(strokes[5], swatch(seed, "main", dark).1);
        }
    }

    #[test]
    fn role_table_and_gray_ladders_stay_in_sync() {
        assert_eq!(ROLES.len(), 7);
        assert_eq!(GRAY_STROKE_LIGHT.len(), ROLES.len());
        assert_eq!(GRAY_STROKE_DARK.len(), ROLES.len());
        assert_eq!(ladder(find("pine").unwrap()).len(), ROLES.len());
    }

    #[test]
    fn prompt_rules_name_every_role_and_only_for_text_formats() {
        for f in [FormatId::Mermaid, FormatId::Dot, FormatId::D2] {
            let rules = prompt_rules(f).unwrap_or_else(|| panic!("{f:?} 应有配色约定"));
            for role in ROLES {
                assert!(rules.contains(role), "{f:?} 的配色约定漏了角色 {role}");
            }
            assert!(rules.contains("色值"), "{f:?} 必须明说「不要写色值」");
        }
        // 画布型没有角色机制：返回 None，调用方就不注入（模型不会写出没人兑现的标记）
        assert!(prompt_rules(FormatId::Drawio).is_none());
        assert!(prompt_rules(FormatId::Excalidraw).is_none());
        assert!(prompt_rules(FormatId::PlantUml).is_none());
    }

    /// PlantUML 第一版无配色：apply/clear/probe 都必须**原样返回而不是 panic**
    /// （clear/block_palette 的早退 match 用 `_ => {}` 兜底，漏了专属分支会撞 unreachable!）。
    #[test]
    fn plantuml_palette_is_a_safe_noop() {
        let src = "@startuml\nclass A\n@enduml\n";
        let a = apply(src, FormatId::PlantUml, "pine", false, true, PaletteMode::OnlyUncolored).unwrap();
        assert!(!a.changed && a.body == src);
        let c = clear(src, FormatId::PlantUml);
        assert!(!c.changed && c.body == src);
        let p = probe(src, FormatId::PlantUml);
        assert!(p.baked.is_none() && p.suggested.is_none());
        assert!(annotate(src, FormatId::PlantUml, false).is_empty());
        assert_eq!(color_traces(src, FormatId::PlantUml), 0);
        assert!(structure_sig(src, FormatId::PlantUml).is_none());
    }

    #[test]
    fn ids_and_role_names_round_trip() {
        assert_eq!(role_class("decide"), "lvl-decide");
        assert_eq!(role_of_class("lvl-decide"), Some("decide"));
        assert_eq!(role_of_class("decide"), None, "没有前缀的不是我们的类");
        assert_eq!(role_of_class("lvl-nope"), None);
        assert_eq!(ids().len(), SEEDS.len());
        assert!(find("graphite").is_none(), "石墨是 UI 强调色，不是图表色系");
        assert!(find("coral").is_none(), "珊瑚落在告警红带里，已换成橄榄");
        assert!(find("pine").is_some());
    }

    #[test]
    fn infos_cover_every_palette_and_role() {
        let all = infos();
        assert_eq!(all.len(), SEEDS.len());
        for p in &all {
            assert_eq!(p.roles.len(), ROLES.len());
            assert!(!p.name_zh.is_empty() && !p.name_en.is_empty());
            assert!(p.roles.iter().all(|r| r.light.fill.starts_with('#') && r.dark.fill.starts_with('#')));
            assert!(p.edge_light.starts_with('#') && p.edge_dark.starts_with('#'));
            assert_ne!(p.edge_light, p.roles[0].light.stroke, "线色不该与节点描边同色");
        }
    }

    #[test]
    fn mermaid_gets_one_classdef_per_used_slot_and_a_class_per_node() {
        let res = paint(&mermaid_flow(), FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert!(res.changed);
        // 只写"这一份文档真的用到的槽位"：不再无脑铺满七个角色（分组槽位是按文档算的，
        // 铺满七个反而看不出哪些是分组色）
        for slot in ["entry", "decide", "ext", "main"] {
            assert!(res.body.contains(&format!("classDef lvl-{slot} fill:#")), "缺 {slot} 的 classDef");
        }
        assert!(!res.body.contains("classDef lvl-note"), "没有 note 节点就不该写它的 classDef");
        assert!(!res.body.contains("classDef lvl-data"));
        // 形状/标签推断：A 是体育场形（入口），C 是菱形（判断），E 标签里有"外部"
        // A 体育场形 = 入口；F 的标签是「结束」也是入口；C 的标签含 "?"
        assert!(res.body.contains("class A,F lvl-entry"), "{}", res.body);
        assert!(res.body.contains("class C lvl-decide"), "{}", res.body);
        assert!(res.body.contains("class E lvl-ext"), "E 的标签里有「外部」：\n{}", res.body);
        assert!(res.body.contains("class B,D lvl-main"), "剩下的走主链路：\n{}", res.body);
    }

    #[test]
    fn dangling_class_def_does_not_block_coloring() {
        // 用户"清掉手写配色"最自然的做法就是删 `classDef` 行，节点上的 `:::catalog` 还在。
        // 以前只要"有类"就算有颜色，这批节点会被整批跳过（实测 80%）。
        let body = "flowchart TD\n    A[开始]:::catalog --> B[写库]:::catalog\n";
        let res = paint(body, FormatId::Mermaid, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert_eq!(res.skipped, 0, "没有 classDef 的类名不构成颜色：\n{}", res.body);
        assert_eq!(res.applied, 2);

        // 真的定义了颜色才拦
        let colored = "flowchart TD\n    A[开始]:::catalog --> B[写库]\n    classDef catalog fill:#f00\n";
        let res = paint(colored, FormatId::Mermaid, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert_eq!((res.applied, res.skipped), (1, 1));
    }

    #[test]
    fn subgraph_members_share_a_group_slot() {
        let body = concat!(
            "flowchart TD\n",
            "    subgraph L_A [接入层]\n",
            "        A1[甲] --> A2[乙]\n",
            "    end\n",
            "    subgraph L_B [业务层]\n",
            "        B1[丙] --> B2[丁]\n",
            "    end\n",
            "    A2 --> B1\n",
        );
        let res = paint(body, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        // 两个组 + 四个节点：组内同槽位、组间不同槽位
        assert!(res.body.contains("class A1,A2 lvl-g"), "接入层要同槽：\n{}", res.body);
        assert!(res.body.contains("class B1,B2 lvl-g"), "业务层要同槽：\n{}", res.body);
        let defs: Vec<&str> = res
            .body
            .lines()
            .filter(|l| l.starts_with("classDef lvl-g"))
            .collect();
        assert_eq!(defs.len(), 2, "两组两个分组槽位：\n{}", res.body);
        assert_ne!(defs[0], defs[1], "不同组必须不同色");
    }

    #[test]
    fn annotate_hands_out_colors_for_every_painted_node() {
        // 前端不再自己查角色表：有槽位的节点必须带回 fill/stroke，
        // 否则源码窗格的色块会退化成空框（而它正是"看得见配色"的全部意义）。
        let body = concat!(
            "flowchart TD\n",
            "    subgraph L_A [接入层]\n",
            "        A1[甲] --> A2[乙]\n",
            "    end\n",
            "    B[丙]:::lvl-risk\n",
        );
        let lines = annotate(body, FormatId::Mermaid, false);
        let nodes: Vec<_> = lines.iter().flat_map(|l| l.nodes.iter()).collect();
        assert!(!nodes.is_empty());
        for n in &nodes {
            assert!(n.role.is_some(), "{} 应该有槽位", n.id);
            let fill = n.fill.as_deref().unwrap_or("");
            let stroke = n.stroke.as_deref().unwrap_or("");
            assert!(fill.starts_with('#') && fill.len() == 7, "{} 没有填充色：{fill:?}", n.id);
            assert!(stroke.starts_with('#'), "{} 没有描边色", n.id);
        }
        let fill_of = |id: &str| nodes.iter().find(|n| n.id == id).and_then(|n| n.fill.clone());
        assert_eq!(fill_of("A1"), fill_of("A2"), "同组同色");
        assert_ne!(fill_of("A1"), fill_of("B"), "分组色与语义角色不同槽");
        // 暗色必须真的换一套（否则"跟随主题"是假的）
        let dark = annotate(body, FormatId::Mermaid, true);
        let dark_fill = dark.iter().flat_map(|l| l.nodes.iter()).find(|n| n.id == "A1").and_then(|n| n.fill.clone());
        assert_ne!(fill_of("A1"), dark_fill);
    }

    /// 源码窗格的标注色块必须跟**文档块里的色系**走，不能用建议色/默认松绿兜底。
    /// 曾经这里把剥过块的 `base` 传给 `block_palette`，永远得到 None —— 选了藕紫
    /// 行首色块还是松绿，看起来像"配色没生效"。
    #[test]
    fn annotate_follows_the_palette_baked_in_the_block() {
        let base = "flowchart TD\n    A[甲]:::lvl-main --> B[乙]:::lvl-main\n";
        let painted = apply(base, FormatId::Mermaid, "lotus", false, true, PaletteMode::All).unwrap();
        assert!(painted.body.contains("id=lotus"), "{}", painted.body);
        let lines = annotate(&painted.body, FormatId::Mermaid, false);
        let node = lines
            .iter()
            .flat_map(|l| l.nodes.iter())
            .find(|n| n.id == "A")
            .expect("A 应该有色块");
        let (lotus_fill, _, _) = swatch(find("lotus").unwrap(), "main", false);
        let (pine_fill, _, _) = swatch(find("pine").unwrap(), "main", false);
        assert_ne!(lotus_fill, pine_fill);
        assert_eq!(node.fill.as_deref(), Some(lotus_fill.as_str()), "标注色块必须用块里的色系");
    }

    #[test]
    fn wrapper_subgraphs_and_frames_get_their_own_tint() {
        // 只包着子分组的"外壳"没有直属节点，按节点首见顺序编号的话它永远拿不到槽位
        // 于是外壳永远是默认的淡黄框（实测 应急防汛部署 的 首发云）。
        let body = concat!(
            "flowchart TD\n",
            "    subgraph OUT [外壳]\n",
            "        subgraph IN [内层]\n",
            "            A1[甲]\n",
            "        end\n",
            "    end\n",
        );
        let res = paint(body, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert!(res.body.contains("style OUT "), "外壳也要有颜色：\n{}", res.body);
        assert!(res.body.contains("style IN "), "{}", res.body);
        // 框与节点的填充不能同色，否则节点会"溶"进背景
        let fill_of = |prefix: &str| -> String {
            res.body
                .lines()
                .find(|l| l.starts_with(prefix))
                .and_then(|l| l.split("fill:").nth(1))
                .map(|x| x.chars().take(7).collect())
                .unwrap_or_default()
        };
        let node_fill = fill_of("classDef lvl-g1"); // A1 的槽位（内层）
        let frame_fill = fill_of("style IN ");
        assert_ne!(node_fill, frame_fill, "框必须比节点浅：\n{}", res.body);
        assert!(node_fill.starts_with('#') && frame_fill.starts_with('#'), "{} {}", node_fill, frame_fill);
    }

    #[test]
    fn mermaid_paints_the_subgraph_frame_too() {
        // 只染节点的话"分区"全靠节点自己，几个大白框还是白框
        let body = concat!(
            "flowchart TD\n",
            "    subgraph L_A [接入层]\n",
            "        A1[甲] --> A2[乙]\n",
            "    end\n",
        );
        let res = paint(body, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert!(res.body.contains("style L_A fill:#"), "框要跟组同色：\n{}", res.body);
        // 嵌套：父框先写、子框后写（后写的赢），否则父色会把子分区盖平
        let nested = concat!(
            "flowchart TD\n",
            "    subgraph OUT [外层]\n",
            "        A0[外]\n",
            "        subgraph IN [内层]\n",
            "            A1[甲]\n",
            "        end\n",
            "    end\n",
        );
        let res2 = paint(nested, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        let out_at = res2.body.find("style OUT ").expect("父框要上色");
        let in_at = res2.body.find("style IN ").expect("子框要上色");
        assert!(out_at < in_at, "父框必须在子框之前：\n{}", res2.body);
        // 重跑仍然幂等（style 行在我们自己的块里，会被整块替换）
        let twice = paint(&res.body, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(twice.body, res.body);
    }

    #[test]
    fn dot_clusters_share_a_group_slot() {
        let body = concat!(
            "digraph G {\n",
            "  subgraph cluster_a {\n",
            "    A [label=\"甲\"];\n",
            "    B [label=\"乙\"];\n",
            "  }\n",
            "  subgraph cluster_b {\n",
            "    C [label=\"丙\"];\n",
            "  }\n",
            "}\n",
        );
        let res = paint(body, FormatId::Dot, "pine", false, PaletteMode::All).unwrap();
        let slot_of = |id: &str| -> String {
            res.body
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{id} [")) && l.contains("fillcolor="))
                .and_then(|l| l.split("fillcolor=\"").nth(1))
                .map(|x| x.chars().take(7).collect())
                .unwrap_or_default()
        };
        assert_eq!(slot_of("A"), slot_of("B"), "同一个 cluster 同色：\n{}", res.body);
        assert_ne!(slot_of("A"), slot_of("C"), "不同 cluster 不同色：\n{}", res.body);
    }

    #[test]
    fn d2_style_blocks_do_not_become_nodes() {
        // 分层架构图开头一大段 `classes: { gov: { style: { fill: … } } }`。
        // 不拦的话 `fill:` / `stroke-width:` 会被当成名叫 fill / stroke-width 的节点，
        // 然后文末给它们各写三行样式 —— 图里凭空多出十几个假节点。
        let body = concat!(
            "classes: {\n",
            "  gov: {\n",
            "    style: {\n",
            "      fill: \"#FFF1F0\"\n",
            "      stroke-width: 2\n",
            "    }\n",
            "  }\n",
            "}\n",
            "a: 甲 {class: gov}\n",
        );
        let scan = d2_nodes(body);
        let ids: Vec<&str> = scan.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec!["a"], "只该有真正的节点：{ids:?}");
        // 类里有填充 ⇒ 这个节点算"已有颜色"
        assert!(scan.nodes[0].has_fill);

        let res = paint(body, FormatId::D2, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert_eq!((res.applied, res.skipped), (0, 1), "{}", res.body);
        // 整篇重排时要照常上色，且不能把假节点写出来
        let all = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(all.body.contains("a.style.fill:"));
        assert!(!all.body.contains("fill.style.fill:"));
    }

    #[test]
    fn d2_inline_class_marks_roles() {
        let body = "a: 甲 {class: lvl-risk}\nb: 乙 {shape: diamond}\n";
        let scan = d2_nodes(body);
        assert_eq!(scan.nodes[0].role, Some("risk"), "行内类名要认得出是我们的角色");
        assert_eq!(scan.nodes[0].label.as_deref(), Some("甲"), "标签不能把 class 属性带上");
        assert_eq!(scan.nodes[1].shape.as_deref(), Some("diamond"));
    }

    #[test]
    fn d2_containers_share_a_group_slot() {
        let body = concat!(
            "组一: {\n",
            "  a: 甲\n",
            "  b: 乙\n",
            "}\n",
            "组二: {\n",
            "  c: 丙\n",
            "}\n",
        );
        let res = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        // 样式必须写在**容器路径**上（审计 2026-11-03 H-10）。
        // 这条测试原来查的是 `a.style.fill:`（顶层裸名）—— 那正好把 bug 当成了正确行为：
        // 写在顶层会让 D2 造出一个同名新节点，容器里的真节点一个都没上色。
        let fill_of = |id: &str| -> String {
            res.body
                .lines()
                .find(|l| l.contains(&format!(".{id}.style.fill:")))
                .map(|l| l.split('"').nth(1).unwrap_or("").to_string())
                .unwrap_or_default()
        };
        assert_eq!(fill_of("a"), fill_of("b"), "同一容器同色：\n{}", res.body);
        assert_ne!(fill_of("a"), fill_of("c"), "不同容器不同色：\n{}", res.body);
        // 任何样式行都不能是顶层裸名
        for id in ["a", "b", "c"] {
            assert!(
                !res.body.lines().any(|l| l.starts_with(&format!("{id}.style."))),
                "样式不能写在顶层裸名上（会造出重复节点）：{id}\n{}",
                res.body
            );
        }
    }

    /// 审计 H-10：含空格 / `#` / `;` 的 id 必须加引号，否则写回的正文直接语法错。
    #[test]
    fn d2_ids_that_need_quoting_are_quoted() {
        let body = "组: {\n  \"my node\": 甲\n  \"节点#1\": 乙\n}\n";
        let res = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(res.body.contains("\"my node\".style.fill:"), "①\n{}", res.body);
        assert!(res.body.contains("\"节点#1\".style.fill:"), "②\n{}", res.body);
        // 未加引号的 `节点#1.style.fill:` 会被 `#` 当注释吃掉，必须不存在
        assert!(!res.body.contains("节点#1.style.fill:"), "③\n{}", res.body);
    }

    /// 审计 H-11：块字符串（`x: |md … |`）里的正文不能被当成节点写回源码。
    ///
    /// 修复前会产出 `正文里有个 { 花括号.style.fill: …` 这类**非法 D2**，整份文档编译不过。
    #[test]
    fn d2_block_string_content_is_never_treated_as_nodes() {
        let body = concat!(
            "x: |md\n",
            "  # 标题\n",
            "  正文里有个 { 花括号\n",
            "  还有 a -> b\n",
            "|\n",
            "y -> z\n",
        );
        let res = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        // 关键：**样式行**里不能出现块字符串的正文（正文本身要原样保留）
        for l in res.body.lines().filter(|l| l.contains(".style.")) {
            for bad in ["正文里有个", "花括号", "还有 a", "标题"] {
                assert!(!l.contains(bad), "块字符串正文被当成节点了：{bad} → {l}");
            }
        }
        // 块外的真节点照常上色
        assert!(
            res.body.lines().any(|l| l.contains("y.style.fill:")),
            "块外的真节点要上色：\n{}",
            res.body
        );
        // 块本身原样保留
        assert!(res.body.contains("正文里有个 { 花括号"), "正文被改动了：{}", res.body);
    }

    /// 审计 CC-1：`|code java`（带空格的语言标记）块里的代码不能被当成节点写回。
    #[test]
    fn d2_code_java_block_content_is_never_treated_as_nodes() {
        let body = "x: |code java\n    int a = 1;\n\tfoo();\n|\ny: 2\n";
        let res = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        for l in res.body.lines().filter(|l| l.contains(".style.")) {
            for bad in ["int a", "foo()", "|code", "code java"] {
                assert!(!l.contains(bad), "代码正文被当成节点了：{bad} → {l}");
            }
        }
        assert!(res.body.contains("x.style.fill:"), "开块声明的节点要上色：\n{}", res.body);
        assert!(res.body.contains("y.style.fill:"), "块外节点要上色：\n{}", res.body);
        // 代码缩进原样保留
        assert!(res.body.contains("    int a = 1;") && res.body.contains("\tfoo();"), "{}", res.body);
    }

    /// 审计 CC-2：|| fence 的 markdown 表格里孤立 | 行不收块，正文不被写回。
    /// 语义实证见 d2syntax 头注释（D2 v0.1.34 + semantics*.cjs）。
    #[test]
    fn d2_double_fence_markdown_table_is_not_split() {
        let body = "x: ||md\n| a | b |\n|\n| c | d |\n||\ny: 2\n";
        let res = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        for l in res.body.lines().filter(|l| l.contains(".style.")) {
            for bad in ["| a |", "| c |", "\"|\""] {
                assert!(!l.contains(bad), "表格正文被当成节点了：{bad} → {l}");
            }
        }
        assert!(res.body.contains("x.style.fill:") && res.body.contains("y.style.fill:"), "{}", res.body);
        assert!(res.body.contains("| a | b |") && res.body.contains("| c | d |"), "表格要原样保留：{}", res.body);
        // 幂等
        let twice = paint(&res.body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(twice.body, res.body);
    }

    /// 审计 CC-2：单 | fence 下内容里的孤立 | 行**就是收尾**（与 D2 编译器一致）。
    /// 扫描器必须如实反映：| 之后的 `there` / `y` 是结构，不是块内容。
    #[test]
    fn d2_single_fence_lone_pipe_closes_like_compiler() {
        let body = "x: |md\nhi\n|\nthere: 2\ny: 3\n";
        let scan = d2_nodes(body);
        let ids: Vec<&str> = scan.nodes.iter().map(|n| n.id.as_str()).collect();
        // 孤立 | 收块后，there / y 是真实节点（D2 自己也这么解析）
        assert!(ids.contains(&"x") && ids.contains(&"there") && ids.contains(&"y"), "{ids:?}");
        assert!(!ids.contains(&"hi"), "块内容 hi 不该是节点：{ids:?}");
    }

    /// 审计 CC-8：引号 id 内的冒号 / 箭头不是语法，写回路径逐字等于原 id 的 d2_id 形式。
    #[test]
    fn d2_quoted_ids_with_colon_and_arrow_round_trip() {
        // 冒号 id
        let body = "\"a:b\": x\nq -> \"a:b\"\n";
        let res = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(res.body.contains("\"a:b\".style.fill:"), "真节点要上色：\n{}", res.body);
        assert!(res.body.contains("(q -> \"a:b\")[0].style.stroke:"), "边引用要带引号 id：\n{}", res.body);
        assert!(!res.body.contains("\na.style.fill:"), "不能造出假节点 a：\n{}", res.body);
        // 箭头 id
        let body = "\"a->b\": x\n";
        let res = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(res.body.contains("\"a->b\".style.fill:"), "{}", res.body);
        assert!(!res.body.contains("(a -> b)"), "不能造出假边：\n{}", res.body);
        // 双减号 id
        let body = "\"a -- b\": x\nq -- \"a -- b\"\n";
        let res = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(res.body.contains("\"a -- b\".style.fill:"), "{}", res.body);
        assert!(res.body.contains("(q -- \"a -- b\")[0].style.stroke:"), "{}", res.body);
    }

    /// 审计 CC-9：只剥一对外层引号，`""a""` 的写回路径保留内层引号。
    #[test]
    fn d2_double_quoted_id_keeps_inner_quotes() {
        let scan = d2_nodes("\"\"a\"\": x\n");
        assert_eq!(scan.nodes[0].id, "\"a\"", "真名是带内层引号的 \"a\"");
        // d2_id 会把内层引号转义，写回路径与真节点一致
        assert_eq!(scan.nodes[0].path, crate::d2syntax::d2_id("\"a\""));
    }

    /// 审计 CC-3：vars / layers / scenarios / steps 块里的键不是节点。
    #[test]
    fn d2_keyword_blocks_do_not_become_nodes() {
        for kw in ["vars", "layers", "scenarios", "steps"] {
            let body = format!("{kw}: {{\n  inner: {{\n    a: x\n  }}\n}}\nb: y\n");
            let scan = d2_nodes(&body);
            let ids: Vec<&str> = scan.nodes.iter().map(|n| n.id.as_str()).collect();
            assert_eq!(ids, vec!["b"], "{kw} 块不该产生假节点：{ids:?}");
            let res = paint(&body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
            assert!(!res.body.contains(&format!("\"{kw}\".")), "不能给 {kw} 写样式：\n{}", res.body);
            assert!(res.body.contains("b.style.fill:"), "{}", res.body);
        }
    }

    /// 审计 M-16：无名 `digraph { … }` / `strict digraph { … }` 的第一个节点不能被吃掉。
    ///
    /// `digraph` 会置 `skip_next_atom`（用来吃掉图名），而 `{` 分支原来不清它 ——
    /// 图名不存在时这个标志就吃掉了第一个真节点。实测 `applied` 应为 2 实得 1。
    #[test]
    fn unnamed_digraph_keeps_its_first_node() {
        for src in [
            "digraph G {\n  a -> b\n}",
            "digraph {\n  a -> b\n}",
            "strict digraph {\n  a -> b\n}",
            "graph {\n  a -- b\n}",
        ] {
            let res = paint(src, FormatId::Dot, "pine", false, PaletteMode::All).unwrap();
            assert_eq!(res.applied, 2, "首节点必须上色：{src}\n→\n{}", res.body);
        }
    }

    /// 审计 M-15：尾部注释里的 `}` 不能把色块挤到图外。
    #[test]
    fn trailing_comment_brace_does_not_push_the_block_outside_the_graph() {
        let body = "digraph G {\n  a -> b\n}\n# 备注：{v1} 生成\n";
        let res = paint(body, FormatId::Dot, "pine", false, PaletteMode::All).unwrap();
        let begin = res.body.find("dgm-palette:begin").expect("要写色块");
        let first_close = res.body.find("\n}\n").expect("图有一个收尾大括号");
        assert!(begin < first_close, "色块必须在图内：\n{}", res.body);
        assert!(res.body.contains("# 备注：{v1} 生成"), "尾部注释要原样保留：\n{}", res.body);
    }

    #[test]
    fn unterminated_palette_block_never_eats_the_document() {
        let body = concat!(
            "flowchart TD\n",
            "  A --> B\n",
            "%% dgm-palette:begin id=pine（x）\n",
            "  C --> D\n",
            "  E --> F\n",
        );
        let res = apply(body, FormatId::Mermaid, "pine", false, true, PaletteMode::All).unwrap();
        // 重点是**正文不能被吃掉**；`changed` 可以是 true（新加了一个配色块）。
        assert!(
            res.body.contains("C --> D") && res.body.contains("E --> F"),
            "正文被吃掉了：\n{}",
            res.body
        );
        assert!(res.body.contains("flowchart TD") && res.body.contains("A --> B"), "{}", res.body);
        // 正常闭合的块照旧能清掉
        let ok = "flowchart TD\n  A --> B\n%% dgm-palette:begin id=pine（x）\n  A.style.fill: \"#fff\"\n%% dgm-palette:end\n";
        let cleared = paint(ok, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert!(cleared.changed, "闭合的块要能被处理");
    }

    #[test]
    fn explicit_role_beats_group() {
        let body = concat!(
            "flowchart TD\n",
            "    subgraph L_A [接入层]\n",
            "        A1[甲] --> A2[乙]:::lvl-risk\n",
            "    end\n",
        );
        let res = paint(body, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert!(res.body.contains("class A2 lvl-risk"), "语义角色优先于分组：\n{}", res.body);
        assert!(res.body.contains("class A1 lvl-g"), "{}", res.body);
    }

    #[test]
    fn group_color_ring_caps_at_nine() {
        // 22 个 subgraph 不能变成 19 个 19° 间隔的色相：超过 9 组按顺序复用
        assert_eq!(group_hue(150.0, 0, 22), group_hue(150.0, 9, 22));
        assert_ne!(group_hue(150.0, 0, 22), group_hue(150.0, 1, 22));
        // 少组时保持 60°（6 组以内）
        let d = (group_hue(150.0, 1, 4) - group_hue(150.0, 0, 4)).rem_euclid(360.0);
        assert!((d - 60.0).abs() < 0.01, "4 组应 60° 一档，实际 {d}");
    }

    #[test]
    fn mermaid_apply_is_idempotent() {
        let once = paint(&mermaid_flow(), FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        let twice = paint(&once.body, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(twice.body, once.body, "重跑必须逐字节一致（否则点两次就多一块）");
        assert!(!twice.changed);
    }

    #[test]
    fn switching_palette_only_changes_colors_not_node_roles() {
        let pine = paint(&mermaid_flow(), FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        let lotus = paint(&pine.body, FormatId::Mermaid, "lotus", false, PaletteMode::All).unwrap();
        assert!(lotus.changed);
        let classes = |s: &str| -> Vec<String> {
            s.lines().filter(|l| l.trim_start().starts_with("class ")).map(|l| l.trim().to_string()).collect()
        };
        assert_eq!(classes(&pine.body), classes(&lotus.body), "换色系不该改角色分配");
        assert_ne!(pine.body, lotus.body);
        let (pine_main, _, _) = swatch(find("pine").unwrap(), "main", false);
        let (lotus_main, _, _) = swatch(find("lotus").unwrap(), "main", false);
        assert_ne!(pine_main, lotus_main);
        assert!(!lotus.body.contains(&pine_main), "旧色值应被替换干净");
        assert!(lotus.body.contains(&lotus_main), "新色值必须已经落进去");
    }

    #[test]
    fn dark_theme_uses_a_different_ladder() {
        let light = paint(&mermaid_flow(), FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        let dark = paint(&mermaid_flow(), FormatId::Mermaid, "pine", true, PaletteMode::All).unwrap();
        assert!(light.body.contains("亮色"));
        assert!(dark.body.contains("暗色"));
        // 暗色阶的填充明显更深
        let fill_of = |s: &str| -> String {
            s.lines()
                .find(|l| l.contains("classDef lvl-main"))
                .and_then(|l| l.split("fill:#").nth(1))
                .map(|x| x.chars().take(6).collect())
                .unwrap_or_default()
        };
        let lum = |hex: &str| -> u32 { u32::from_str_radix(hex, 16).unwrap_or(0) };
        assert!(lum(&fill_of(&dark.body)) < lum(&fill_of(&light.body)), "暗色填充应更深");
    }

    #[test]
    fn only_uncolored_skips_hand_picked_colors() {
        let body = "flowchart TD\n    A[开始]\n    style A fill:#f00\n    B[结束]\n".to_string();
        let res = paint(&body, FormatId::Mermaid, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert_eq!((res.applied, res.skipped), (1, 1), "A 被跳过、B 上色");
        // A 被跳过 ⇒ 不在任何 class 语句里；B 在
        let class_lines: Vec<&str> = res.body.lines().filter(|l| l.trim_start().starts_with("class ")).collect();
        assert!(class_lines.iter().all(|l| !l.contains("A")), "{class_lines:?}");
        assert!(class_lines.iter().any(|l| l.contains("B")));
        // 手写的 style 一个字都不动
        assert!(res.body.contains("style A fill:#f00"));
    }

    #[test]
    fn all_mode_removes_the_inline_style_that_would_win() {
        let body = "flowchart TD\n    A[开始]\n    style A fill:#f00\n".to_string();
        let res = paint(&body, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert!(!res.body.contains("style A fill:#f00"), "整篇重排必须删掉覆盖用的 style");
        assert!(res.body.contains("class A lvl-entry"));
        assert_eq!(res.styles_removed, 1, "被覆盖的 style 必须删掉并如实计数");
    }

    #[test]
    fn mermaid_refuses_non_flowchart() {
        let err = paint("sequenceDiagram\n A->>B: hi\n", FormatId::Mermaid, "pine", false, PaletteMode::All)
            .unwrap_err();
        assert!(err.contains("flowchart"), "{err}");
    }

    #[test]
    fn dot_nodes_are_appended_inside_the_graph_and_keep_their_style() {
        let body = "\
digraph G {
    rankdir=LR;
    A [shape=box, style=\"rounded\"];
    A -> B;
    B [shape=diamond, label=\"是否通过?\"];
    C [label=\"外部网关\"];
}
";
        let res = paint(body, FormatId::Dot, "indigo", false, PaletteMode::OnlyUncolored).unwrap();
        assert!(res.changed);
        // 追加在收尾大括号之前
        let end = res.body.rfind('}').unwrap();
        assert!(res.body[..end].contains("dgm-palette:end"), "块必须在 digraph 内");
        assert!(res.body.contains("fillcolor=\"#"));
        assert!(res.body.contains("A [fillcolor=") && res.body.contains("style=\"filled,rounded\""));
        assert!(res.body.contains("B [fillcolor="), "菱形 → decide，也要上色");
        assert!(res.body.contains("C [fillcolor="), "C 的标签是「外部网关」→ ext");
    }

    #[test]
    fn dot_apply_is_idempotent_and_skips_explicit_fills() {
        let body = "digraph G {\n  A [fillcolor=\"#123456\"];\n  B [shape=diamond];\n}\n";
        let once = paint(body, FormatId::Dot, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert_eq!(once.skipped, 1, "A 已有 fillcolor，跳过它");
        assert!(!once.body.contains("A [fillcolor=\"#") || once.body.contains("#123456"));
        let twice = paint(&once.body, FormatId::Dot, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert_eq!(twice.body, once.body);
    }

    /// 审计 CC-6：单行 DOT 文档配色幂等、clear 清得干净。
    #[test]
    fn dot_single_line_apply_is_idempotent_and_clears() {
        let body = "digraph G { a -> b }";
        let once = paint(body, FormatId::Dot, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(once.applied, 2);
        // begin/end 标记必须独占一行（否则下一轮 strip_block 认不出）
        assert!(once.body.lines().any(|l| l.trim().starts_with("// dgm-palette:begin")), "{}", once.body);
        let twice = paint(&once.body, FormatId::Dot, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(twice.body, once.body, "单行 DOT 第二次配色应幂等");
        assert!(!twice.changed);
        // 只有一块
        assert_eq!(once.body.matches("dgm-palette:begin").count(), 1);
        // clear 清干净
        let cleared = clear_paint(&once.body, FormatId::Dot);
        assert!(!cleared.body.contains("dgm-palette:begin"), "clear 后不该残留色块：{}", cleared.body);
        assert!(cleared.body.contains("a -> b"), "用户正文要保留：{}", cleared.body);
    }

    #[test]
    fn d2_roles_come_from_class_shape_and_label() {
        let body = "\
direction: right
a: 开始
b.shape: diamond
c: 外部网关
a -> b
b -> c
";
        let res = paint(body, FormatId::D2, "ochre", true, PaletteMode::OnlyUncolored).unwrap();
        assert!(res.changed);
        assert!(res.body.contains("b.style.fill:"));
        assert!(res.body.contains("dgm-palette:end"));
        assert_eq!(res.applied, 3);
    }

    #[test]
    fn d2_apply_is_idempotent() {
        let body = "a -> b\nb: 外部\n";
        let once = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        let twice = paint(&once.body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(twice.body, once.body);
        assert!(!twice.changed);
    }

    /// 带标签的边必须用 `(a -> b)[0]` 引用。只写 `(a -> b)` 时 D2 会把它当成
    /// 另一条无标签边 —— 用户看到的就是"一根箭头变成两根"。
    #[test]
    fn d2_labeled_edges_are_indexed_not_duplicated() {
        let body = "a -> b: \"msg\"\n";
        let r = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(r.body.contains("(a -> b)[0].style.stroke: \""), "{}", r.body);
        assert!(!r.body.contains("(a -> b).style.stroke:"), "{}", r.body);
    }

    /// 写回必须保留原运算符：`--` 换成 `->` 会语法错，`<-` 换成 `->` 会改错边。
    #[test]
    fn d2_edge_operators_are_preserved() {
        let r = paint("a -- b\nc <- d\n", FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(r.body.contains("(a -- b)[0].style.stroke: \""), "{}", r.body);
        assert!(r.body.contains("(c <- d)[0].style.stroke: \""), "{}", r.body);
        assert!(!r.body.contains("(a -> b)"), "{}", r.body);
        assert!(!r.body.contains("(c -> d)"), "{}", r.body);
    }

    /// 同一对端点之间的多条边靠下标区分；按文档顺序生成，幂等。
    #[test]
    fn d2_parallel_edges_get_distinct_indices() {
        let body = "a -> b: \"one\"\na -> b: \"two\"\n";
        let r = paint(body, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(r.body.contains("(a -> b)[0].style.stroke: \""), "{}", r.body);
        assert!(r.body.contains("(a -> b)[1].style.stroke: \""), "{}", r.body);
    }

    /// `<->` 的引用形态在 D2 里不稳定（实测会多画一条），宁可不改它的线色。
    #[test]
    fn d2_bidirectional_edges_are_left_alone() {
        let r = paint("a <-> b\n", FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(!r.body.contains("(a <-> b)"), "{}", r.body);
        assert!(!r.body.contains("(a -> b)"), "{}", r.body);
    }

    #[test]
    fn edges_take_the_palette_but_stay_quiet() {
        // 线是"结构"，只借一点色系倾向：三种格式各有一条统一定义
        let m = paint(&mermaid_flow(), FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert!(m.body.contains("'lineColor': '#"), "{}", m.body);
        let d = paint("digraph G {\n  A -> B;\n}\n", FormatId::Dot, "pine", false, PaletteMode::All).unwrap();
        assert!(d.body.contains("edge [color=\"#"), "{}", d.body);
        let t = paint("a -> b\n", FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(t.body.contains("(a -> b)[0].style.stroke: \"#"), "{}", t.body);

        // 换色系 ⇒ 线色跟着换
        let line = |s: &str| {
            s.lines().find(|l| l.contains("lineColor")).unwrap_or("").trim().to_string()
        };
        let m2 = paint(&m.body, FormatId::Mermaid, "lotus", false, PaletteMode::All).unwrap();
        assert_ne!(line(&m.body), line(&m2.body), "线色没跟着色系走");

        // 线色要比节点描边更淡（饱和度压低），否则 5 条以上边会抢注意力
        let edge_hex = line(&m.body)
            .split("lineColor': '")
            .nth(1)
            .and_then(|r| r.split('\'').next())
            .unwrap_or("")
            .to_string();
        let (_, main_stroke, _) = swatch(find("pine").unwrap(), "main", false);
        assert_ne!(edge_hex, main_stroke, "线色不该与节点描边同色");
        let sat = |hex: &str| {
            let rgb: Vec<f32> = (1..).step_by(2).take(3)
                .map(|k| u8::from_str_radix(&hex[k..k + 2], 16).unwrap_or(0) as f32 / 255.0)
                .collect();
            let mx = rgb.iter().cloned().fold(0.0f32, f32::max);
            let mn = rgb.iter().cloned().fold(1.0f32, f32::min);
            if mx <= 0.0 { 0.0 } else { (mx - mn) / mx }
        };
        assert!(sat(&edge_hex) < sat(&main_stroke), "线色 {edge_hex} 应比节点描边 {main_stroke} 更淡");
    }

    /// 关键回归：上一轮**自己写进去的**填充/类名，不能被当成"用户已有颜色"。
    ///
    /// 曾经三个格式都在"剥自己那块"之前扫描，于是第二次换色系时：
    /// DOT 看到自己写的 fillcolor → 跳过全部节点；D2 看到自己写的 style.fill → 同样跳过；
    /// 用户看到的是"点了没反应"。
    #[test]
    fn switching_palette_in_only_uncolored_mode_recolors_our_own_output() {
        let cases: [(FormatId, &str); 3] = [
            (FormatId::Mermaid, "flowchart TD\n    A([开始]) --> B[写库]\n"),
            (FormatId::Dot, "digraph G {\n  A -> B;\n}\n"),
            (FormatId::D2, "a -> b\n"),
        ];
        for (fmt, body) in cases {
            let first = paint(body, fmt, "pine", false, PaletteMode::OnlyUncolored).unwrap();
            assert!(first.changed, "{fmt:?} 第一次应当上色");
            let second = paint(&first.body, fmt, "lotus", false, PaletteMode::OnlyUncolored).unwrap();
            assert!(second.changed, "{fmt:?} 换色系后应当变色（不是跳过全部节点）");
            assert_eq!(second.skipped, 0, "{fmt:?} 不该把上一轮自己的输出当成用户颜色");
            let (fill, _, _) = swatch(find("lotus").unwrap(), "main", false);
            assert!(second.body.contains(&fill), "{fmt:?} 没写进新色值：{}", second.body);
        }
    }

    #[test]
    fn edges_can_be_turned_off() {
        // 关掉时：节点照常上色，但一个线色都不写（三种格式各自验证）
        let m = apply(&mermaid_flow(), FormatId::Mermaid, "pine", false, false, PaletteMode::All).unwrap();
        assert!(m.body.contains("classDef lvl-main fill:#"), "节点色仍要在");
        assert!(!m.body.contains("lineColor"), "不该再写线色：{}", m.body);

        let d = apply("digraph G {\n  A -> B;\n}\n", FormatId::Dot, "pine", false, false, PaletteMode::All).unwrap();
        assert!(d.body.contains("fillcolor=\"#"));
        assert!(!d.body.contains("edge [color="), "{}", d.body);

        let t = apply("a -> b\n", FormatId::D2, "pine", false, false, PaletteMode::All).unwrap();
        assert!(t.body.contains("a.style.fill:"));
        assert!(!t.body.contains(".style.stroke: \"#5"), "不该写线色：{}", t.body);
    }

    #[test]
    fn turning_edges_back_on_adds_them_without_touching_node_colors() {
        let off = apply(&mermaid_flow(), FormatId::Mermaid, "pine", false, false, PaletteMode::All).unwrap();
        let on = apply(&off.body, FormatId::Mermaid, "pine", false, true, PaletteMode::All).unwrap();
        assert!(on.body.contains("lineColor"), "{}", on.body);
        // 节点色那几行不变（只多了线色一行）
        let defs = |s: &str| -> Vec<String> {
            s.lines().filter(|l| l.starts_with("classDef")).map(|l| l.to_string()).collect()
        };
        assert_eq!(defs(&off.body), defs(&on.body));
    }

    #[test]
    fn clear_removes_only_what_we_generated() {
        let body = "flowchart TD\n    A([开始]) --> B[写库]\n    style B fill:#f00\n";
        let painted = paint(body, FormatId::Mermaid, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert!(painted.body.contains("dgm-palette:begin"));
        let cleared = clear(&painted.body, FormatId::Mermaid);
        assert!(cleared.changed);
        assert!(!cleared.body.contains("classDef"), "我们的块必须整块消失：{}", cleared.body);
        assert!(!cleared.body.contains("dgm-palette"), "{}", cleared.body);
        assert!(cleared.body.contains("style B fill:#f00"), "手写样式一个都不能碰");
        // 再清一次：没东西可删，如实报"没变"
        let again = clear(&cleared.body, FormatId::Mermaid);
        assert!(!again.changed);
        assert_eq!(again.body, cleared.body);
    }

    #[test]
    fn clear_covers_all_three_formats_and_ignores_canvas() {
        for (fmt, body) in [
            (FormatId::Mermaid, "flowchart TD\n    A --> B\n"),
            (FormatId::Dot, "digraph G {\n  A -> B;\n}\n"),
            (FormatId::D2, "a -> b\n"),
        ] {
            let painted = paint(body, fmt, "pine", false, PaletteMode::All).unwrap();
            let cleared = clear(&painted.body, fmt);
            assert!(cleared.changed, "{fmt:?} 应能清掉");
            assert!(!cleared.body.contains("dgm-palette"), "{fmt:?}: {}", cleared.body);
        }
        // 画布型本来就没什么可清：返回"没变"，不报错
        let c = clear("{}", FormatId::Drawio);
        assert!(!c.changed);
        assert_eq!(c.body, "{}");
    }

    #[test]
    fn probe_reads_back_the_baked_palette() {
        let painted = paint(&mermaid_flow(), FormatId::Mermaid, "lotus", false, PaletteMode::All).unwrap();
        let p = probe(&painted.body, FormatId::Mermaid);
        assert_eq!(p.baked.as_deref(), Some("lotus"), "块头里的 id 要能读回来");
        assert!(p.suggested.is_none(), "已经烘焙过就别再建议别的");
    }

    #[test]
    fn probe_resolves_legacy_blocks_without_id() {
        // 3.11.3/3.11.4 早期生成的块只有中文名，没有 id=
        let body = "flowchart TD\n    A --> B\n%% dgm-palette:begin（Diagramon 自动配色 · 藕紫 · 亮色）\n%% dgm-palette:end\n";
        assert_eq!(probe(body, FormatId::Mermaid).baked.as_deref(), Some("lotus"));
    }

    #[test]
    fn probe_suggests_by_what_the_diagram_is_made_of() {
        // 数据/存储占多数 → 黛蓝
        let data = "flowchart TD\n    A[(用户库)] --> B[(订单库)]\n    B --> C[(日志库)]\n    C --> D[写库]\n";
        assert_eq!(probe(data, FormatId::Mermaid).suggested.as_deref(), Some("indigo"));
        // 异常占 15% 以上 → 赭石
        let risky = "flowchart TD\n    A[调用] --> B[支付失败]\n    B --> C[超时]\n    C --> D[写入]\n";
        assert_eq!(probe(risky, FormatId::Mermaid).suggested.as_deref(), Some("ochre"));
        // 界面词 → 藕紫
        let ui = "flowchart TD\n    A[登录页面] --> B[按钮点击]\n";
        assert_eq!(probe(ui, FormatId::Mermaid).suggested.as_deref(), Some("lotus"));
        // 什么都没看出来 → 品牌松绿
        let plain = "flowchart TD\n    A --> B\n";
        assert_eq!(probe(plain, FormatId::Mermaid).suggested.as_deref(), Some("pine"));
        // 自动挑色永远不挑钨灰（线框档，挑过去会让人以为图坏了）
        for body in [data, risky, ui, plain, mermaid_flow().as_str()] {
            assert_ne!(probe(body, FormatId::Mermaid).suggested.as_deref(), Some("tungsten"));
        }
    }

    #[test]
    fn annotate_maps_lines_to_the_roles_apply_would_use() {
        let body = concat!(
            "flowchart TD\n",
            "    A([开始]):::lvl-entry --> B{是否通过?}\n",
            "    B --> C[(用户库)]\n",
            "    C --> D[发送通知]\n",
            "    style D fill:#f00\n",
        );
        let lines = annotate(body, FormatId::Mermaid, false);
        let at = |n: u32| -> Vec<(String, Option<String>)> {
            lines
                .iter()
                .find(|l| l.line == n)
                .map(|l| l.nodes.iter().map(|x| (x.id.clone(), x.role.clone())).collect())
                .unwrap_or_default()
        };
        // 每个节点只在**首次出现的那行**标一次（否则同一节点在每条边上都重复标色）
        assert_eq!(at(2), vec![("A".into(), Some("entry".into())), ("B".into(), Some("decide".into()))]);
        assert_eq!(at(3), vec![("C".into(), Some("data".into()))]);
        // D 带手写颜色 → 不会上色，标注成 None（源码里画虚框"保持原样"）
        assert_eq!(at(4), vec![("D".into(), None)]);
        // `style` 行没有节点 → 不出现
        assert!(lines.iter().all(|l| l.line != 5), "style 行不该有标注");
    }

    #[test]
    fn annotate_covers_dot_and_d2_and_ignores_canvas() {
        let dot = annotate("digraph G {\n  A [shape=diamond];\n  B [fillcolor=red];\n}", FormatId::Dot, false);
        assert_eq!(dot[0].line, 2);
        assert_eq!(dot[0].nodes[0].role.as_deref(), Some("decide"));
        assert!(dot.iter().any(|l| l.nodes.iter().any(|n| n.id == "B" && n.role.is_none())));

        let d2 = annotate("a: 开始\nb.shape: diamond\n", FormatId::D2, false);
        assert!(d2.iter().any(|l| l.line == 1 && l.nodes[0].role.as_deref() == Some("entry")));
        assert!(annotate("{}", FormatId::Drawio, false).is_empty());
    }

    #[test]
    fn color_traces_counts_what_clear_cannot_remove() {
        let body = "flowchart TD\n    A[开始] --> B[写库]\n    style A fill:#f00\n    classDef x fill:#0f0\n";
        assert_eq!(color_traces(body, FormatId::Mermaid), 2);
        // 我们自己的块不算"痕迹"（它本来就是 clear 负责的部分）
        let painted = paint(body, FormatId::Mermaid, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert_eq!(color_traces(&painted.body, FormatId::Mermaid), 2);
        // 清完之后痕迹条数不变（我们的块没了，手写的还在）
        let cleared = clear(&painted.body, FormatId::Mermaid);
        assert_eq!(color_traces(&cleared.body, FormatId::Mermaid), 2);
        // DOT / D2 各自的关键字
        assert_eq!(color_traces("digraph G {\n A [fillcolor=red];\n}\n", FormatId::Dot), 1);
        assert_eq!(color_traces("a.style.fill: \"#fff\"\n", FormatId::D2), 1);
        // 注释里的颜色不算
        assert_eq!(color_traces("# style.fill: red\n", FormatId::D2), 0);
    }

    #[test]
    fn structure_sig_ignores_colors_but_catches_structure_changes() {
        let a = "flowchart TD\n    A --> B\n    B --> C\n";
        let colored = paint(a, FormatId::Mermaid, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(
            structure_sig(a, FormatId::Mermaid),
            structure_sig(&colored.body, FormatId::Mermaid),
            "上色不该改变结构签名"
        );
        let restructured = "flowchart TD\n    A --> B\n    B --> D\n";
        assert_ne!(
            structure_sig(a, FormatId::Mermaid),
            structure_sig(restructured, FormatId::Mermaid),
            "换了节点就必须报出来（AI 清洗时靠它拒绝改坏图）"
        );
    }

    #[test]
    fn scan_reports_traces_and_signature_together() {
        let body = "flowchart TD\n    A --> B\n    style A fill:#f00\n";
        let s = scan(body, FormatId::Mermaid);
        assert_eq!(s.traces, 1);
        assert_eq!(s.sig.as_deref(), Some("A,B"));
    }

    #[test]
    fn probe_reads_canvas_markers() {
        let drawio = r#"<mxfile><diagram><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="a" value="A" vertex="1" parent="1" style="rounded=1;dgmPalette=pine;"/></root></mxGraphModel></diagram></mxfile>"#;
        assert_eq!(probe(drawio, FormatId::Drawio).baked.as_deref(), Some("pine"));
        assert!(probe("<mxfile/>", FormatId::Drawio).baked.is_none());
        assert!(probe("<mxfile/>", FormatId::Drawio).suggested.is_none());

        let ex = r#"{"type":"excalidraw","version":2,"elements":[{"id":"a","type":"rectangle","customData":{"dgmPalette":"lotus"}}]}"#;
        assert_eq!(probe(ex, FormatId::Excalidraw).baked.as_deref(), Some("lotus"));
    }

    const DRAWIO_SRC: &str = r#"<mxfile host="Diagramon"><diagram id="p1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="a" value="入口" vertex="1" parent="1" style="ellipse;whiteSpace=wrap;html=1;"/><mxCell id="b" value="处理" vertex="1" parent="1" style="rounded=1;"/><mxCell id="e" edge="1" parent="1" source="a" target="b" style="endArrow=classic;"/></root></mxGraphModel></diagram></mxfile>"#;

    #[test]
    fn drawio_palette_round_trips_and_clears() {
        let r = paint(DRAWIO_SRC, FormatId::Drawio, "pine", false, PaletteMode::All).unwrap();
        assert!(r.changed);
        assert_eq!(r.applied, 2, "两个顶点都该上色：{}", r.body);
        assert!(r.body.contains("dgmPalette=pine"), "{}", r.body);
        assert!(r.body.contains("fillColor="), "{}", r.body);
        assert!(r.body.contains("dgmOrigFillColor=-"), "{}", r.body);
        // 边只改线色，不复制边
        assert!(r.body.contains("id=\"e\"") && r.body.contains("strokeColor="), "{}", r.body);

        let again = paint(&r.body, FormatId::Drawio, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(again.body, r.body, "重跑必须逐字节一致");
        assert!(!again.changed);

        let c = clear_paint(&r.body, FormatId::Drawio);
        assert!(c.changed);
        assert!(!c.body.contains("dgmPalette"), "{}", c.body);
        assert!(!c.body.contains("fillColor="), "{}", c.body);
        assert!(!c.body.contains("dgmOrig"), "{}", c.body);
    }

    /// OnlyUncolored：用户手写颜色的 cell 不能被动；没有颜色的仍要上色。
    #[test]
    fn drawio_container_frame_is_lighter_than_the_nodes_inside_it() {
        let src = r#"<mxfile><diagram><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="outer" value="外层" vertex="1" parent="1" style="swimlane;whiteSpace=wrap;html=1;"/><mxCell id="inner" value="内层" vertex="1" parent="outer" style="rounded=1;whiteSpace=wrap;html=1;"/></root></mxGraphModel></diagram></mxfile>"#;
        let r = paint(src, FormatId::Drawio, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(r.applied, 2, "框和内层节点都该上色：{}", r.body);
        let cells = drawio_cells(&r.body);
        let colors = |id: &str| {
            let cell = cells.iter().find(|c| c.id == id).unwrap();
            let e = style_entries(&cell.style);
            (
                style_get(&e, "fillColor").unwrap_or("").to_string(),
                style_get(&e, "strokeColor").unwrap_or("").to_string(),
            )
        };
        let (outer_fill, outer_stroke) = colors("outer");
        let (inner_fill, inner_stroke) = colors("inner");
        assert_ne!(outer_fill, inner_fill, "外层框不能和内层节点同填充色：{}", r.body);
        assert_ne!(outer_stroke, inner_stroke, "外层框不能和内层节点同描边色：{}", r.body);
    }

    #[test]
    fn drawio_imported_subgraph_rectangles_are_frames_too() {
        // Mermaid 的 drawio 导入器把 subgraph 画成普通矩形（没有 swimlane/container），
        // 只靠 parent 链表示嵌套；这里必须按"有子节点"识别为框，否则整棵子树会落到
        // 外层 group 的同一个槽位里，框和节点全是一种颜色。
        let src = r#"<mxfile><diagram><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="g" parent="1" vertex="1" style="group;transparentBounds=1;"/><mxCell id="outer" value="外层" parent="g" vertex="1" style="html=1;whiteSpace=wrap;verticalAlign=top;"/><mxCell id="inner" value="内层" parent="outer" vertex="1" style="html=1;whiteSpace=wrap;verticalAlign=top;"/><mxCell id="node" value="节点" parent="inner" vertex="1" style="html=1;whiteSpace=wrap;rounded=1;"/></root></mxGraphModel></diagram></mxfile>"#;
        let r = paint(src, FormatId::Drawio, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(r.applied, 3, "两个框和一个节点都该上色：{}", r.body);
        let cells = drawio_cells(&r.body);
        let colors = |id: &str| {
            let cell = cells.iter().find(|c| c.id == id).unwrap();
            let e = style_entries(&cell.style);
            (
                style_get(&e, "fillColor").unwrap_or("").to_string(),
                style_get(&e, "strokeColor").unwrap_or("").to_string(),
            )
        };
        let group = cells.iter().find(|c| c.id == "g").unwrap();
        assert!(!group.style.contains("dgmPalette"), "group 壳不该被上色：{}", r.body);
        let (outer_fill, outer_stroke) = colors("outer");
        let (inner_fill, inner_stroke) = colors("inner");
        let (node_fill, node_stroke) = colors("node");
        assert_ne!(outer_fill, inner_fill, "外层框与内层框不能同色：{}", r.body);
        assert_ne!(outer_stroke, inner_stroke, "外层框与内层框不能同描边：{}", r.body);
        assert_ne!(inner_fill, node_fill, "内层框与节点不能同色：{}", r.body);
        assert_ne!(inner_stroke, node_stroke, "内层框与节点不能同描边：{}", r.body);
        assert_ne!(outer_fill, node_fill, "外层框与节点不能同色：{}", r.body);
    }

    #[test]
    fn drawio_only_uncolored_keeps_hand_painted_cells() {
        let src = DRAWIO_SRC.replace(
            "style=\"rounded=1;\"",
            "style=\"rounded=1;fillColor=#ff0000;strokeColor=#aa0000;\"",
        );
        let r = paint(&src, FormatId::Drawio, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert_eq!(r.applied, 1, "只有没颜色的入口该上色：{}", r.body);
        assert!(r.body.contains("fillColor=#ff0000"), "手写颜色被覆盖：{}", r.body);
    }

    /// Mermaid → drawio 的导入器把主题色写成 `light-dark(...)`；这不是用户手写颜色，
    /// 否则整张转换图都会被 OnlyUncolored 跳过（状态栏报"跳过 N 个已有颜色"）。
    #[test]
    fn drawio_theme_defaults_are_not_hand_colors() {
        let src = DRAWIO_SRC.replace(
            "style=\"ellipse;whiteSpace=wrap;html=1;\"",
            "style=\"ellipse;whiteSpace=wrap;html=1;fillColor=light-dark(#ECECFF,#1f2020);strokeColor=light-dark(#9370DB,#cccccc);\"",
        );
        let r = paint(&src, FormatId::Drawio, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert_eq!(r.applied, 2, "主题默认色不该被跳过：{}", r.body);
        assert_eq!(r.skipped, 0);
        assert!(!r.body.contains("fillColor=light-dark("), "{}", r.body);
        assert!(r.body.contains("dgmOrigFillColor=light-dark("), "原主题色要存起来：{}", r.body);
    }

    #[test]
    fn excalidraw_palette_round_trips_and_clears() {
        let src = r##"{"type":"excalidraw","version":2,"elements":[{"id":"a","type":"rectangle","x":0,"y":0,"width":100,"height":50,"strokeColor":"#ff0000","backgroundColor":"#ffffff","version":1,"versionNonce":1},{"id":"t","type":"text","x":10,"y":10,"width":80,"height":20,"text":"入口","containerId":"a","strokeColor":"#00ff00","version":1,"versionNonce":1},{"id":"e","type":"arrow","x":100,"y":50,"width":80,"height":0,"strokeColor":"#0000ff","version":1,"versionNonce":1}],"appState":{},"files":{}}"##;
        let r = paint(src, FormatId::Excalidraw, "pine", false, PaletteMode::All).unwrap();
        assert!(r.changed);
        assert_eq!(r.applied, 2, "shape + 它的绑定文本各自改色：{}", r.body);
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_ne!(v["elements"][0]["strokeColor"], "#ff0000");
        assert_eq!(v["elements"][0]["customData"]["dgmOriginal"]["strokeColor"], "#ff0000");
        assert_ne!(v["elements"][2]["strokeColor"], "#0000ff", "边线没变：{}", r.body);
        assert!(r.body.contains("dgmPalette"), "{}", r.body);
        assert!(r.body.contains("dgmOriginal"), "{}", r.body);

        let again = paint(&r.body, FormatId::Excalidraw, "pine", false, PaletteMode::All).unwrap();
        assert_eq!(again.body, r.body, "重跑必须逐字节一致");
        assert!(!again.changed);

        let c = clear_paint(&r.body, FormatId::Excalidraw);
        assert!(c.changed);
        assert!(c.body.contains("\"strokeColor\":\"#ff0000\""), "原色没恢复：{}", c.body);
        assert!(c.body.contains("\"strokeColor\":\"#00ff00\""), "{}", c.body);
        assert!(c.body.contains("\"strokeColor\":\"#0000ff\""), "{}", c.body);
        assert!(!c.body.contains("dgmPalette"), "{}", c.body);
        assert!(!c.body.contains("dgmOriginal"), "{}", c.body);
    }

    #[test]
    fn excalidraw_only_uncolored_keeps_hand_painted_elements() {
        let src = r##"{"type":"excalidraw","version":2,"elements":[{"id":"a","type":"rectangle","strokeColor":"#ff0000","backgroundColor":"#ffffff","version":1,"versionNonce":1}],"appState":{},"files":{}}"##;
        let r = paint(src, FormatId::Excalidraw, "pine", false, PaletteMode::OnlyUncolored).unwrap();
        assert!(!r.changed);
        assert_eq!(r.applied, 0);
        assert!(r.body.contains("#ff0000"), "{}", r.body);
    }

    /// 外层大矩形包含内部节点时，内外不能落到同一个 main 槽。
    #[test]
    fn excalidraw_containment_gives_inner_nodes_their_own_slot() {
        let src = r##"{"type":"excalidraw","version":2,"elements":[{"id":"outer","type":"rectangle","x":0,"y":0,"width":400,"height":200,"strokeColor":"#1e1e1e","backgroundColor":"transparent","groupIds":["g"],"version":1,"versionNonce":1},{"id":"inner","type":"rectangle","x":20,"y":20,"width":100,"height":50,"strokeColor":"#1e1e1e","backgroundColor":"transparent","groupIds":["g"],"version":1,"versionNonce":1},{"id":"dia","type":"diamond","x":200,"y":40,"width":80,"height":80,"strokeColor":"#1e1e1e","backgroundColor":"transparent","groupIds":["g"],"version":1,"versionNonce":1}],"appState":{},"files":{}}"##;
        let r = paint(src, FormatId::Excalidraw, "pine", false, PaletteMode::All).unwrap();
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        let outer = v["elements"][0]["backgroundColor"].as_str().unwrap().to_string();
        let inner = v["elements"][1]["backgroundColor"].as_str().unwrap().to_string();
        let dia = v["elements"][2]["backgroundColor"].as_str().unwrap().to_string();
        assert_ne!(outer, inner, "外层与内部节点同色：{} / {}", outer, inner);
        assert_ne!(inner, dia, "同层内部节点也没分槽：{} / {}", inner, dia);
    }

    fn clear_paint(body: &str, format: FormatId) -> PaletteApplyRes {
        clear(body, format)
    }

    #[test]
    fn unknown_palette_is_a_loud_error() {
        let err = paint("flowchart TD\n A\n", FormatId::Mermaid, "nope", false, PaletteMode::All).unwrap_err();
        assert!(err.contains("nope") && err.contains("pine"), "{err}");
    }

    #[test]
    fn dots_in_labels_do_not_create_phantom_nodes() {
        // 属性里的值不能当成节点（`rankdir=LR` / `label="a.b"`）
        let nodes = dot_nodes("digraph G {\n rankdir=LR;\n A [label=\"a.b\"];\n A -> B;\n}\n");
        let ids: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec!["A", "B"], "{ids:?}");
    }

    #[test]
    fn edge_attributes_are_not_mistaken_for_node_attributes() {
        let nodes = dot_nodes("digraph G {\n A -> B [style=dashed];\n B [shape=diamond];\n}\n");
        let b = nodes.iter().find(|n| n.id == "B").unwrap();
        assert_eq!(b.attrs.get("style").map(String::as_str), None, "边的 style 不该挂到 B 上");
        assert_eq!(b.attrs.get("shape").map(String::as_str), Some("diamond"));
    }

    /// 容器声明带标签（`accessLayer: "接入层" {`）时，节点路径必须只含容器 id。
    /// 旧实现把整行 ``accessLayer: "接入层"`` 当组名，写回成
    /// `"accessLayer: \"接入层".lb.style.fill` —— 不存在的节点，D2 编译失败。
    #[test]
    fn d2_container_labels_do_not_leak_into_node_paths() {
        let src = "g: \"组\" {\n  a\n  b\n}\n";
        let r = paint(src, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(r.body.contains("g.a.style.fill:"), "{}", r.body);
        assert!(r.body.contains("g.b.style.fill:"), "{}", r.body);
        assert!(!r.body.contains("\"g: \\\"组\\\"\""), "{}", r.body);
    }

    /// 容器外的边用 `组.节点` 引用；写回样式时必须解析成**真实节点的 path**，
    /// 不能整体加引号（那会变成另一个普通节点，`(...)[0]` 报 indexed edge does not exist）。
    #[test]
    fn d2_qualified_edges_resolve_to_nested_node_paths() {
        let src = "g: \"组\" {\n  a\n}\ng.a -> b: \"x\"\n";
        let r = paint(src, FormatId::D2, "pine", false, PaletteMode::All).unwrap();
        assert!(r.body.contains("(g.a -> b)[0].style.stroke:"), "{}", r.body);
        assert!(!r.body.contains("(\"g.a\""), "{}", r.body);
    }

    /// Mermaid 架构图（带标签容器、`classDef`、容器外边）转成 D2 后再上色：
    /// 产物里不能出现把容器声明写进节点路径的行，边也要指向嵌套路径。
    #[test]
    fn converted_mermaid_architecture_survives_palette_repaint() {
        let src = r#"flowchart LR
    subgraph accessLayer[接入层]
        lb[负载均衡<br>172.21.106.138]
        apiProxy[API 代理]
    end
    subgraph serviceLayer[服务层]
        dataApi[通用数据接口]
    end
    lb --> apiProxy
    apiProxy --> dataApi
    classDef lvl-data fill:#ecd5e6,stroke:#b34d99,color:#4d2343
    class dataApi lvl-data
    style accessLayer fill:#f2f4f5,stroke:#a2b8cd,color:#364759
"#;
        let d2 = crate::convert::mermaid_to_d2(src).expect("convert").body;
        let r = paint(&d2, FormatId::D2, "indigo", false, PaletteMode::OnlyUncolored).unwrap();
        assert!(r.body.contains("accessLayer.lb.style.fill:"), "{}", r.body);
        assert!(r.body.contains("serviceLayer.dataApi.style.fill:"), "{}", r.body);
        assert!(r.body.contains("(accessLayer.lb -> accessLayer.apiProxy)[0].style.stroke:"), "{}", r.body);
        assert!(r.body.contains("(accessLayer.apiProxy -> serviceLayer.dataApi)[0].style.stroke:"), "{}", r.body);
        assert!(!r.body.contains("\"accessLayer: \\\"接入层\\\"\""), "{}", r.body);
    }

    #[test]
    fn d2_block_head_key_ignores_labels_and_quoted_colons() {
        assert_eq!(d2_block_head_key("g: \"x:y\""), "g");
        assert_eq!(d2_block_head_key("\"a:b\": \"标签\""), "a:b");
        assert_eq!(d2_block_head_key("plain"), "plain");
        assert_eq!(d2_block_head_key("classes:"), "classes");
    }
}
