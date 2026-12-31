//! Code Agent discovery, preference and pre-execution routing.
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use async_trait::async_trait;
use cortana_claude_code::ClaudeCode;
use cortana_codex::Codex;
use cortana_core::{
    BoxError, EntryKind, Hook, Message, RunContext, TapeEntry, TapeStore, Tool, ToolCall,
    ToolContext, ToolDecision, ToolError, ToolResult, ToolSpec,
};
use cortana_live::{is_task, task_id, thread};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    app::{AppSettings, strip_interjection_frame},
    config::ClaudeCodeApproval,
    layerfs::{BusyWorkspaceGuard, LayerfsManager},
    policy::owner_context,
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CodeAgentId {
    ClaudeCode,
    Codex,
    Dsh,
}

pub(crate) struct CodeAgentSpec {
    pub id: CodeAgentId,
    pub label: &'static str,
    pub tool: &'static str,
    pub sessions_tool: &'static str,
    pub default_command: &'static str,
    aliases: &'static [&'static str],
}

pub(crate) static CODE_AGENTS: &[CodeAgentSpec] = &[
    CodeAgentSpec {
        id: CodeAgentId::ClaudeCode,
        label: "Claude Code",
        tool: "claude_code",
        sessions_tool: "claude_code_sessions",
        default_command: "claude",
        aliases: &["claude code", "claude-code", "claude_code", "claude"],
    },
    CodeAgentSpec {
        id: CodeAgentId::Codex,
        label: "Codex",
        tool: "codex",
        sessions_tool: "codex_sessions",
        default_command: "codex",
        aliases: &["openai codex", "codex cli", "codex"],
    },
    CodeAgentSpec {
        id: CodeAgentId::Dsh,
        label: "DeepSeek Harness",
        tool: "dsh",
        sessions_tool: "dsh_sessions",
        default_command: "dsh",
        aliases: &[
            "deepseek harness",
            "deepseek-harness",
            "deepseek_harness",
            "dsh",
        ],
    },
];

impl CodeAgentId {
    pub(crate) fn spec(self) -> &'static CodeAgentSpec {
        CODE_AGENTS
            .iter()
            .find(|s| s.id == self)
            .expect("registered Code Agent")
    }
}

/// Only configured agents have an approval mode. Executable availability is checked at launch.
#[derive(Clone, Copy, Default)]
pub(crate) struct CodeAgentPolicy {
    pub configured_default: Option<CodeAgentId>,
    pub claude_code: Option<ClaudeCodeApproval>,
    pub codex: Option<ClaudeCodeApproval>,
    pub dsh: Option<ClaudeCodeApproval>,
}

impl CodeAgentPolicy {
    pub(crate) fn approval(self, id: CodeAgentId) -> Option<ClaudeCodeApproval> {
        match id {
            CodeAgentId::ClaudeCode => self.claude_code,
            CodeAgentId::Codex => self.codex,
            CodeAgentId::Dsh => self.dsh,
        }
    }

    pub(crate) fn enabled(self) -> impl Iterator<Item = &'static CodeAgentSpec> {
        let preferred = self.configured_default.unwrap_or(CodeAgentId::ClaudeCode);
        std::iter::once(preferred.spec())
            .chain(CODE_AGENTS.iter().filter(move |a| a.id != preferred))
            .filter(move |a| self.approval(a.id).is_some())
    }

    pub(crate) fn effective_default(self) -> Option<CodeAgentId> {
        self.enabled().next().map(|agent| agent.id)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AgentSet(u32);

impl AgentSet {
    fn bit(id: CodeAgentId) -> u32 {
        let index = CODE_AGENTS
            .iter()
            .position(|a| a.id == id)
            .expect("registered Code Agent");
        1u32 << index
    }

    fn insert(&mut self, id: CodeAgentId) {
        self.0 |= Self::bit(id);
    }

    fn remove(&mut self, id: CodeAgentId) {
        self.0 &= !Self::bit(id);
    }

    fn contains(self, id: CodeAgentId) -> bool {
        (self.0 & Self::bit(id)) != 0
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn single(self) -> Option<CodeAgentId> {
        if self.0.count_ones() != 1 {
            return None;
        }
        CODE_AGENTS
            .get(self.0.trailing_zeros() as usize)
            .map(|a| a.id)
    }

    fn iter(self) -> impl Iterator<Item = CodeAgentId> {
        CODE_AGENTS
            .iter()
            .filter(move |a| self.contains(a.id))
            .map(|a| a.id)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AgentIntent {
    assigned: AgentSet,
    excluded: AgentSet,
}

impl AgentIntent {
    fn assign(&mut self, id: CodeAgentId) {
        self.excluded.remove(id);
        self.assigned.insert(id);
    }

    fn exclude(&mut self, id: CodeAgentId) {
        self.assigned.remove(id);
        self.excluded.insert(id);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MentionRole {
    Assign,
    Exclude,
    Neutral,
}

#[derive(Clone, Copy, Debug)]
struct Mention {
    start: usize,
    end: usize,
    id: CodeAgentId,
}

const CLAUSE_SEPS: &[char] = &['。', '！', '？', '；', '，', ',', ';', '!', '?', '\n'];
const WRAP_CHARS: &[char] = &[
    '`', '"', '\'', '「', '」', '『', '』', '“', '”', '‘', '’', '(', ')', '（', '）', '[', ']',
];

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

fn clean_owner_text(text: &str) -> String {
    // Strip reply-context blocks, quotes, MCP prompts, URLs, path spans, and dotted
    // filenames before matching so CJK text directly abutting an alias or path is kept.
    static FILE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[a-z0-9_@+~.-]*\.[a-z0-9_][a-z0-9_.-]*").unwrap());
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:~[/\\]|[/\\]|[a-z]:[/\\]|[a-z0-9_@+~.-]+[/\\])[a-z0-9_@+~./\\:-]*")
            .unwrap()
    });
    static URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)[a-z][a-z0-9+.-]*://[^\s，。！？、；「」“”`"<>]+"#).unwrap()
    });

    let mut out = String::new();
    let mut skip_reply_block = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("[Desktop reply context") || line.starts_with("[Telegram reply context")
        {
            skip_reply_block = true;
            continue;
        }
        if skip_reply_block {
            if line.starts_with("[End Desktop reply context")
                || line.starts_with("[End Telegram reply context")
            {
                skip_reply_block = false;
            }
            continue;
        }
        if line.starts_with('>') || line.starts_with("[MCP prompt") {
            continue;
        }
        let line = URL.replace_all(line, " ");
        let line = PATH.replace_all(&line, " ");
        let line = FILE.replace_all(&line, " ");
        out.push_str(&line);
        out.push('\n');
    }
    out.make_ascii_lowercase();
    out
}

fn find_mentions(text: &str) -> Vec<Mention> {
    let mut hits = Vec::new();
    for agent in CODE_AGENTS {
        for alias in agent.aliases {
            for (start, name) in text.match_indices(alias) {
                let end = start + name.len();
                if !text[..start].ends_with(is_ident_char)
                    && !text[end..].starts_with(is_ident_char)
                {
                    hits.push(Mention {
                        start,
                        end,
                        id: agent.id,
                    });
                }
            }
        }
    }
    hits.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then((b.end - b.start).cmp(&(a.end - a.start)))
    });
    let mut out = Vec::with_capacity(hits.len());
    let mut cursor = 0;
    for hit in hits {
        if hit.start >= cursor {
            cursor = hit.end;
            out.push(hit);
        }
    }
    out
}

fn first_ascii_word(text: &str) -> &str {
    let trimmed = text.trim_start();
    let end = trimmed
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .unwrap_or(trimmed.len());
    &trimmed[..end]
}

fn is_object_mention(raw_right: &str) -> bool {
    const ZH_OBJECTS: &[&str] = &[
        "设置",
        "配置",
        "页面",
        "界面",
        "表单",
        "按钮",
        "开关",
        "选项",
        "入口",
        "侧边栏",
        "侧栏",
        "菜单",
        "卡片",
        "弹窗",
        "样式",
        "布局",
        "文案",
        "图标",
        "状态",
        "回显",
        "文档",
        "源码",
        "代码",
        "模块",
        "插件",
        "接口",
        "协议",
        "参数",
        "环境变量",
        "权限",
        "审批",
        "规则",
        "沙盒",
        "日志",
        "报错",
        "错误",
        "异常",
        "崩溃",
        "问题",
        "故障",
        "缺陷",
        "会话列表",
        "历史",
        "账单",
        "账号",
        "登录",
        "认证",
        "密钥",
        "版本",
        "更新",
        "发布",
        "默认",
        "启用",
        "停用",
        "禁用",
        "支持",
        "兼容",
        "显示",
        "隐藏",
        "放在",
        "放进",
        "归入",
        "合并",
        "区别",
        "差异",
        "对比",
        "原理",
        "机制",
        "限制",
        "超时",
        "为什么",
        "为何",
        "为啥",
        "怎么",
        "如何",
        "是否",
        "能不能",
        "能否",
    ];
    const EN_OBJECTS: &[&str] = &[
        "setting",
        "settings",
        "config",
        "configuration",
        "page",
        "screen",
        "view",
        "ui",
        "form",
        "button",
        "toggle",
        "option",
        "options",
        "sidebar",
        "menu",
        "card",
        "modal",
        "dialog",
        "layout",
        "style",
        "styles",
        "copy",
        "icon",
        "status",
        "doc",
        "docs",
        "documentation",
        "readme",
        "source",
        "code",
        "module",
        "crate",
        "plugin",
        "api",
        "protocol",
        "rpc",
        "arg",
        "args",
        "env",
        "permission",
        "permissions",
        "approval",
        "approvals",
        "rule",
        "rules",
        "sandbox",
        "log",
        "logs",
        "error",
        "errors",
        "crash",
        "crashes",
        "failure",
        "failures",
        "issue",
        "issues",
        "bug",
        "bugs",
        "problem",
        "problems",
        "sessions",
        "history",
        "billing",
        "account",
        "login",
        "auth",
        "token",
        "key",
        "version",
        "versions",
        "release",
        "releases",
        "default",
        "support",
        "integration",
        "wrapper",
        "adapter",
        "difference",
        "differences",
        "comparison",
    ];

    let possessive = raw_right
        .trim_start()
        .strip_prefix("'s")
        .or_else(|| raw_right.trim_start().strip_prefix("’s"))
        .filter(|rest| rest.is_empty() || rest.starts_with(|c: char| !c.is_ascii_alphanumeric()));
    if let Some(rest) = possessive {
        return EN_OBJECTS.contains(&first_ascii_word(rest));
    }

    let right =
        raw_right.trim_start_matches(|c: char| c.is_whitespace() || WRAP_CHARS.contains(&c));
    if let Some(rest) = right.strip_prefix('的')
        && !rest.starts_with('话')
    {
        return true;
    }
    if ZH_OBJECTS.iter().any(|word| right.starts_with(word)) {
        return true;
    }
    EN_OBJECTS.contains(&first_ascii_word(right))
}

fn is_excluded(left: &str) -> bool {
    static ZH_EXCLUDE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:",
            r"(?:不要|别|不用|不必|无需|不需要|不希望|不想|禁止|避免|切勿|勿用|莫用|勿|",
            r"而非|而不是|除了|跳过|排除|不走|不让|不叫|不派|不交给|不调用|不使用|不选|不换|不切)",
            r"(?:再|继续|总是|一直|默认|直接|先|随便|偷偷|自动|都|也|去|来|只|仅)*",
            r"(?:用|使用|采用|选用|改用|换用|调用|启用|启动|派给|派|交给|交由|交|转给|让|叫|请|走|由|拿|通过|切换到|切换为|切换成|切到|切回|换成|换到|跑|开)?",
            r"|",
            r"(?:不能|不可|不可以|不是)",
            r"(?:再|继续|总是|一直|默认|直接|先|都|也|去|来|只|仅)*",
            r"(?:用|使用|采用|选用|改用|换用|调用|派给|派|交给|交由|让|叫|请|走|由|拿|通过|切换到|切换为|切到|换成|跑)",
            r"|",
            r"^\s*不是",
            r")$"
        ))
        .unwrap()
    });
    static EN_EXCLUDE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:^|[^a-z0-9_-])(?:",
            r"(?:don't|do\s+not|doesn't|never|stop|avoid|skip|without|instead\s+of|rather\s+than|other\s+than|except(?:\s+for)?)",
            r"(?:\s+(?:always|just|still|keep|ever|by\s+default))*",
            r"(?:\s+(?:using|use|running|run|calling|call|invoking|invoke|asking|ask|letting|let|having|have|",
            r"delegating(?:\s+(?:this|it))?\s+to|assigning(?:\s+(?:this|it))?\s+to|routing(?:\s+(?:this|it))?\s+to|",
            r"switching\s+to|picking|pick|choosing|choose|trying|try|via|with|by))?",
            r"|",
            r"(?:not|no)\s+(?:(?:always|just|still|by\s+default)\s+)*(?:using|use|running|run|calling|call|invoking|invoke|",
            r"asking|ask|letting|let|having|have|delegating(?:\s+(?:this|it))?\s+to|assigning(?:\s+(?:this|it))?\s+to|",
            r"routing(?:\s+(?:this|it))?\s+to|switching\s+to|picking|pick|choosing|choose|via|with|by)",
            r"|",
            r"^\s*(?:not|no)",
            r")(?:\s+the)?$"
        ))
        .unwrap()
    });
    static NON_EXCLUDE_QUESTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:是不是(?:用|使用|让|叫|调用)|(?:^|[^a-z0-9_-])why\s+not(?:\s+(?:use|using|try|trying|run|running))?)$")
            .unwrap()
    });

    if NON_EXCLUDE_QUESTION.is_match(left) {
        return false;
    }
    ZH_EXCLUDE.is_match(left) || EN_EXCLUDE.is_match(left)
}

fn is_assigned(left: &str, right: &str) -> bool {
    const ZH_COMPOUND_NON_ASSIGN: &[&str] = &[
        "启用", "停用", "禁用", "复用", "适用", "常用", "引用", "占用", "可用", "通用", "专用",
        "申请", "邀请", "由于", "理由", "路由", "自由", "叫做", "名叫", "替换", "拿走", "移走",
        "带走", "删走",
    ];
    const ZH_LEAD_IN: &[&str] = &[
        "", "请", "这次", "这回", "现在", "先", "再", "然后", "接着", "直接", "可以", "那就",
        "还是",
    ];
    const ZH_DELEGATE_RIGHT: &[&str] = &[
        "帮我",
        "帮咱",
        "帮忙",
        "给我",
        "替我",
        "来写",
        "来改",
        "来修",
        "来做",
        "来处理",
        "来查",
        "来看看",
        "来跑",
        "来测",
        "来审",
        "来 review",
        "去写",
        "去改",
        "去修",
        "去查",
        "去跑",
        "负责",
        "看看",
        "修一下",
        "改一下",
        "查一下",
        "跑一下",
        "测一下",
        "审一下",
    ];
    static ZH_NON_DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:怎么|如何|怎样|为何|为什么|为啥|能不能|能否|可不可以|是否|是不是|",
            r"平时|通常|以前|之前|原来|原本|本来|习惯|曾经|默认)",
            r"(?:来|去|直接|先|再)?(?:用|使用|采用|让|叫|请|调用|走|启动|运行)$"
        ))
        .unwrap()
    });
    static ZH_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:",
            r"改用|换用|选用|使用|采用|调用|派给|交给|交由|转给|发给|委托给|委托|",
            r"指定用|指定由|指定|切换到|切换为|切换成|切换至|切到|切回|切为|换成|换到|换回|",
            r"通过|经由|借助|启动|运行|",
            r"请用|帮我用|给我用|替我用|先用|再用|就用|只用|仅用|都用|直接用|还是用|继续用|试试用|试着用|优先用|统一用|要用|想用|",
            r"让|叫|请|派|用|由|走|拿",
            r")$"
        ))
        .unwrap()
    });
    static ZH_NEW_SESSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:新开|新建|开|启动)一个?$").unwrap());
    static EN_NON_DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:^|[^a-z0-9_-])(?:",
            r"(?:how\s+to|why(?:\s+(?:does|did|do|would|should|is|are))?|can\s+(?:we|i|you)|could\s+(?:we|i|you)|whether\s+to|",
            r"usually|normally|generally|previously|used\s+to)\s+(?:use|using|run|running|call|calling|invoke|invoking|let|ask|have)",
            r"|",
            r"(?:wrong|trouble|compatible|compatibility|compare|compared|comparing|integrate|integration|conflict|conflicts|help|dealing|stuck|works|working)\s+with",
            r"|",
            r"(?:caused|triggered|returned|thrown|reported|generated|created|produced|written|owned)\s+by",
            r")(?:\s+the)?$"
        ))
        .unwrap()
    });
    static EN_PROBLEM_WITH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?:^|[^a-z0-9_-])(?:issue|issues|problem|problems|bug|bugs|error|errors|crash|crashes|fail|failing|failure)\s+with(?:\s+the)?$",
        )
        .unwrap()
    });
    static EN_ACTION_VERB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?:^|[^a-z0-9_-])(?:fix|solve|debug|patch|resolve|handle|reproduce|investigate|check|test|inspect|analyze|diagnose|refactor|implement|review|edit|write|update|run|build)(?:ing)?(?:$|[^a-z0-9_-])",
        )
        .unwrap()
    });
    static EN_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:^|[^a-z0-9_-])(?:",
            r"use|using|ask|asking|have|let|letting|run|running|invoke|invoking|call|calling|",
            r"try|trying|pick|picking|choose|choosing|prefer|preferring|",
            r"assign(?:ing)?(?:\s+(?:this|it))?\s+to|delegat(?:e|ing)(?:\s+(?:this|it))?\s+to|",
            r"hand(?:ing)?(?:\s+(?:this|it))?\s+(?:off\s+)?to|send(?:ing)?(?:\s+(?:this|it))?\s+to|rout(?:e|ing)(?:\s+(?:this|it))?\s+to|",
            r"switch(?:ing)?\s+to|via|with|by",
            r")(?:\s+the)?$"
        ))
        .unwrap()
    });
    static EN_NEW_SESSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[^a-z0-9_-])(?:start|open|create|launch)(?:ing)?(?:\s+a)?(?:\s+new)?$")
            .unwrap()
    });

    if ZH_NEW_SESSION.is_match(left)
        && (right.starts_with("会话") || first_ascii_word(right) == "session")
    {
        return true;
    }
    if EN_NEW_SESSION.is_match(left) && first_ascii_word(right) == "session" {
        return true;
    }
    let left_core = left.strip_suffix("一下").unwrap_or(left);
    if !ZH_COMPOUND_NON_ASSIGN
        .iter()
        .any(|w| left_core.ends_with(w))
        && !ZH_NON_DIRECTIVE.is_match(left_core)
        && !(left_core.contains("默认")
            && (left_core.ends_with("切到")
                || left_core.ends_with("切换到")
                || left_core.ends_with("换成")))
        && (ZH_ASSIGN.is_match(left_core) || left_core.ends_with("试试"))
    {
        return true;
    }
    let problem_with = EN_PROBLEM_WITH.is_match(left) && !EN_ACTION_VERB.is_match(left);
    if !EN_NON_DIRECTIVE.is_match(left) && !problem_with && EN_ASSIGN.is_match(left) {
        return true;
    }
    let trimmed_left = left.trim();
    if ZH_LEAD_IN.contains(&trimmed_left) && ZH_DELEGATE_RIGHT.iter().any(|w| right.starts_with(w))
    {
        return true;
    }
    if matches!(
        trimmed_left,
        "" | "please" | "now" | "then" | "first" | "just"
    ) && matches!(first_ascii_word(right), "please" | "pls")
    {
        return true;
    }
    false
}

fn is_conjunction_bridge(raw_left: &str) -> bool {
    let trimmed = raw_left.trim_matches(|c: char| c.is_whitespace() || WRAP_CHARS.contains(&c));
    matches!(
        trimmed,
        "和" | "与"
            | "及"
            | "或"
            | "或者"
            | "跟"
            | "以及"
            | "、"
            | "/"
            | "&"
            | "+"
            | "and"
            | "or"
            | "nor"
    )
}

fn parse_standalone_or_vocative(cleaned: &str) -> Option<CodeAgentId> {
    let mentions = find_mentions(cleaned);
    let first = *mentions.first()?;

    // Case 1: whole message consists solely of one agent's alias(es) + optional polite suffix.
    if mentions.iter().all(|m| m.id == first.id) {
        let mut remainder = String::new();
        let mut cursor = 0;
        for m in &mentions {
            remainder.push_str(&cleaned[cursor..m.start]);
            remainder.push(' ');
            cursor = m.end;
        }
        remainder.push_str(&cleaned[cursor..]);
        let tokens: Vec<_> = remainder
            .split(|c: char| {
                c.is_whitespace()
                    || WRAP_CHARS.contains(&c)
                    || "，。！？、；：/.:,;!?-+&".contains(c)
            })
            .filter(|s| !s.is_empty())
            .collect();
        const POLITE: &[&str] = &[
            "吧", "呢", "就行", "即可", "可以", "好的", "好", "行", "啊", "呀", "请", "please",
            "pls", "thanks", "thank", "you", "ok", "okay",
        ];
        if tokens.iter().all(|t| POLITE.contains(t)) {
            return Some(first.id);
        }
    }

    // Case 2: leading vocative "<agent>, <imperative>" / "<agent>: <imperative>".
    let prefix =
        cleaned[..first.start].trim_matches(|c: char| c.is_whitespace() || WRAP_CHARS.contains(&c));
    if matches!(prefix, "" | "请" | "hey" | "hi" | "please") {
        let rest = cleaned[first.end..]
            .trim_start_matches(|c: char| c.is_whitespace() || WRAP_CHARS.contains(&c));
        if let Some(after_sep) = rest.strip_prefix([',', '，', ':', '：']) {
            let body = after_sep.trim_start();
            const ZH_IMPERATIVE: &[&str] = &[
                "帮我", "帮咱", "帮忙", "给我", "替我", "修", "改", "查", "看", "写", "跑", "测",
                "审", "分析", "重构", "实现", "排查", "处理", "检查", "来", "去",
            ];
            const EN_IMPERATIVE: &[&str] = &[
                "fix",
                "check",
                "inspect",
                "review",
                "run",
                "test",
                "write",
                "edit",
                "update",
                "implement",
                "refactor",
                "debug",
                "investigate",
                "analyze",
                "please",
                "help",
            ];
            if ZH_IMPERATIVE.iter().any(|w| body.starts_with(w))
                || EN_IMPERATIVE.contains(&first_ascii_word(body))
            {
                return Some(first.id);
            }
        }
    }
    None
}

fn parse_agent_intent(text: &str) -> AgentIntent {
    let cleaned = clean_owner_text(text);
    let mut intent = AgentIntent::default();
    for clause in cleaned.split(CLAUSE_SEPS) {
        let mentions = find_mentions(clause);
        if mentions.is_empty() {
            continue;
        }
        let mut prev_role = MentionRole::Neutral;
        for (i, m) in mentions.iter().enumerate() {
            let prev_end = if i == 0 { 0 } else { mentions[i - 1].end };
            let next_start = mentions.get(i + 1).map_or(clause.len(), |n| n.start);
            let raw_left = &clause[prev_end..m.start];
            let raw_right = &clause[m.end..next_start];
            let left =
                raw_left.trim_end_matches(|c: char| c.is_whitespace() || WRAP_CHARS.contains(&c));
            let right = raw_right
                .trim_start_matches(|c: char| c.is_whitespace() || WRAP_CHARS.contains(&c));

            let role = if is_object_mention(raw_right) {
                MentionRole::Neutral
            } else if is_excluded(left) {
                MentionRole::Exclude
            } else if is_assigned(left, right) {
                MentionRole::Assign
            } else if i > 0 && prev_role != MentionRole::Neutral && is_conjunction_bridge(raw_left)
            {
                prev_role
            } else {
                MentionRole::Neutral
            };

            match role {
                MentionRole::Assign => intent.assign(m.id),
                MentionRole::Exclude => intent.exclude(m.id),
                MentionRole::Neutral => {}
            }
            prev_role = role;
        }
    }
    if intent.assigned.is_empty()
        && let Some(id) = parse_standalone_or_vocative(&cleaned)
        && !intent.excluded.contains(id)
    {
        intent.assign(id);
    }
    intent
}

// Some(default) means a real owner turn without a directive. In that case a
// model-authored task prompt must never become the owner's choice.
fn latest_owner_turn(entries: &[TapeEntry]) -> Option<AgentIntent> {
    let entries = &entries[owner_context::boundary(entries)..];
    let owners: Vec<_> = owner_context::owner_entries(entries, false).collect();
    let &(last_entry, _) = owners.last()?;
    let turn_start = entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message(Message::Assistant(reply))
                if entry.id < last_entry.id && reply.tool_calls.is_empty() =>
            {
                Some(entry.id)
            }
            _ => None,
        })
        .unwrap_or(0);
    let messages: Vec<_> = owners
        .into_iter()
        .filter(|(entry, _)| entry.id > turn_start)
        .map(|(_, text)| text)
        .collect();
    Some(parse_agent_intent(&messages.join("\n")))
}

fn latest_task_turn(entries: &[TapeEntry]) -> Option<AgentIntent> {
    let last = entries
        .iter()
        .rposition(|entry| matches!(entry.kind, EntryKind::Message(Message::User(_))))?;
    let mut messages = Vec::new();
    for entry in entries[..=last].iter().rev() {
        match &entry.kind {
            EntryKind::Message(Message::Assistant(reply)) if reply.tool_calls.is_empty() => break,
            EntryKind::Message(Message::User(text)) => {
                messages.push(strip_interjection_frame(text).unwrap_or(text))
            }
            _ => {}
        }
    }
    messages.reverse();
    Some(parse_agent_intent(&messages.join("\n")))
}

struct InFlightTurn {
    agent: CodeAgentId,
    workspace_id: String,
    _busy: BusyWorkspaceGuard,
}

type InFlightMap = Arc<Mutex<HashMap<String, InFlightTurn>>>;

/// Wraps each Code Agent turn so an active busy lease is held through the turn + post-turn
/// durability checkpoint and released immediately if the tool future is cancelled or dropped.
struct AgentTurnTool {
    inner: Arc<dyn Tool>,
    in_flight: InFlightMap,
    layerfs: Option<LayerfsManager>,
}

struct DropReleaseGuard {
    in_flight: InFlightMap,
    call_id: String,
    armed: bool,
}

impl Drop for DropReleaseGuard {
    fn drop(&mut self) {
        if self.armed {
            self.in_flight.lock().unwrap().remove(&self.call_id);
        }
    }
}

#[async_trait]
impl Tool for AgentTurnTool {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<String, ToolError> {
        let mut release = DropReleaseGuard {
            in_flight: Arc::clone(&self.in_flight),
            call_id: ctx.call.id.clone(),
            armed: true,
        };
        let out = self.inner.call(ctx, args).await;
        let turn = self.in_flight.lock().unwrap().remove(&ctx.call.id);
        release.armed = false;
        if let Some(turn) = turn {
            if let Some(layerfs) = self.layerfs.as_ref().filter(|l| l.enabled()) {
                let session_id = out
                    .as_ref()
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|v| v.get("session").and_then(Value::as_str).map(str::to_owned));
                // `turn._busy` stays held across the durability checkpoint and drops even on cancel.
                layerfs
                    .finish_code_agent_turn(&turn.workspace_id, turn.agent, session_id.as_deref())
                    .await;
            }
            drop(turn);
        }
        out
    }
}

/// Wraps each Code Agent session lookup so querying by a source repository `cwd`
/// also discovers sessions executed inside LayerFS mounts imported from that source, and
/// annotates LayerFS-managed sessions with `source_root` and workspace metadata.
struct SessionsLookupTool {
    agent: CodeAgentId,
    inner: Arc<dyn Tool>,
    layerfs: LayerfsManager,
}

impl SessionsLookupTool {
    fn annotate(&self, item: &mut Value) {
        let Some(obj) = item.as_object_mut() else {
            return;
        };
        let Some(sid) = obj.get("id").and_then(Value::as_str) else {
            return;
        };
        let recorded_cwd = obj.get("cwd").and_then(Value::as_str).map(Path::new);
        if let Some(meta) = self.layerfs.session_metadata(self.agent, sid, recorded_cwd) {
            obj.insert("layerfs_managed".into(), Value::Bool(true));
            obj.insert("source_root".into(), json!(meta.source_root));
            obj.insert("layerfs_workspace".into(), json!(meta.workspace_id));
            obj.insert("layerfs_project".into(), json!(meta.project_id));
            obj.insert("layerfs_state".into(), json!(meta.state));
            obj.insert("layerfs_mount_path".into(), json!(meta.mount_path));
        }
    }
}

#[async_trait]
impl Tool for SessionsLookupTool {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<String, ToolError> {
        // Single-session detail view: delegate directly and enrich if LayerFS-managed.
        if args.get("session").and_then(Value::as_str).is_some() {
            let raw = self.inner.call(ctx, args).await?;
            let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
                return Ok(raw);
            };
            self.annotate(&mut val);
            return Ok(val.to_string());
        }

        // Directory-filtered list mode: merge direct `cwd` matches + matching LayerFS mount matches.
        if let Some(cwd_str) = args
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mounts = self
                .layerfs
                .matching_mount_paths_for_cwd(Path::new(cwd_str));
            if mounts.is_empty() {
                let raw = self.inner.call(ctx, args).await?;
                let Ok(mut items) = serde_json::from_str::<Vec<Value>>(&raw) else {
                    return Ok(raw);
                };
                for item in &mut items {
                    self.annotate(item);
                }
                return Ok(serde_json::to_string(&items)?);
            }

            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 50) as usize;

            let raw_direct = self.inner.call(ctx, args.clone()).await?;
            let mut merged: Vec<Value> = serde_json::from_str(&raw_direct).unwrap_or_default();
            let mut seen: HashSet<String> = merged
                .iter()
                .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();

            for mount in mounts {
                let sub_args = json!({ "cwd": mount, "limit": limit });
                if let Ok(raw_mount) = self.inner.call(ctx, sub_args).await
                    && let Ok(mount_items) = serde_json::from_str::<Vec<Value>>(&raw_mount)
                {
                    for item in mount_items {
                        let id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if !id.is_empty() && seen.insert(id) {
                            merged.push(item);
                        }
                    }
                }
            }

            for item in &mut merged {
                self.annotate(item);
            }
            merged.sort_by(|a, b| {
                let la = a.get("last_used").and_then(Value::as_u64).unwrap_or(0);
                let lb = b.get("last_used").and_then(Value::as_u64).unwrap_or(0);
                lb.cmp(&la)
            });
            merged.truncate(limit);
            return Ok(serde_json::to_string(&merged)?);
        }

        // Unfiltered list mode: delegate and enrich LayerFS-managed entries.
        let raw = self.inner.call(ctx, args).await?;
        let Ok(mut items) = serde_json::from_str::<Vec<Value>>(&raw) else {
            return Ok(raw);
        };
        for item in &mut items {
            self.annotate(item);
        }
        Ok(serde_json::to_string(&items)?)
    }
}

pub(crate) struct CodeAgentDispatcher {
    store: Arc<dyn TapeStore>,
    pub policy: CodeAgentPolicy,
    claude_code: Option<ClaudeCode>,
    codex: Option<Codex>,
    dsh: Option<cortana_codex::SessionAgent>,
    layerfs: Option<LayerfsManager>,
    in_flight: InFlightMap,
}

impl CodeAgentDispatcher {
    pub(crate) fn new(
        settings: &AppSettings,
        store: Arc<dyn TapeStore>,
        layerfs: Option<LayerfsManager>,
    ) -> Self {
        Self {
            store,
            policy: CodeAgentPolicy {
                configured_default: settings.configured_default,
                claude_code: settings
                    .claude_code
                    .as_ref()
                    .map(|_| settings.claude_code_approval.unwrap_or_default()),
                codex: settings
                    .codex
                    .as_ref()
                    .map(|_| settings.codex_approval.unwrap_or_default()),
                dsh: settings
                    .dsh
                    .as_ref()
                    .map(|_| settings.dsh_approval.unwrap_or_default()),
            },
            claude_code: settings.claude_code.clone(),
            codex: settings.codex.clone(),
            dsh: settings.dsh.clone(),
            layerfs,
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut out: Vec<Arc<dyn Tool>> = self
            .policy
            .enabled()
            .flat_map(|agent| {
                let raw = match agent.id {
                    CodeAgentId::ClaudeCode => self.claude_code.as_ref().unwrap().tools(),
                    CodeAgentId::Codex => self.codex.as_ref().unwrap().tools(),
                    CodeAgentId::Dsh => self.dsh.as_ref().unwrap().tools(),
                };
                raw.into_iter().map(move |t| -> Arc<dyn Tool> {
                    let name = t.spec().name;
                    if name == agent.tool {
                        Arc::new(AgentTurnTool {
                            inner: t,
                            in_flight: Arc::clone(&self.in_flight),
                            layerfs: self.layerfs.clone(),
                        })
                    } else if name == agent.sessions_tool
                        && let Some(layerfs) = self.layerfs.clone()
                    {
                        Arc::new(SessionsLookupTool {
                            agent: agent.id,
                            inner: t,
                            layerfs,
                        })
                    } else {
                        t
                    }
                })
            })
            .collect();
        if let Some(layerfs) = &self.layerfs {
            out.extend(layerfs.tools());
        }
        out
    }

    async fn session_cwd(&self, id: CodeAgentId, session: &str) -> Option<PathBuf> {
        let items = self.sessions(id).await.ok()?;
        items.into_iter().find_map(|item| {
            (item["id"].as_str() == Some(session))
                .then(|| item["cwd"].as_str().map(PathBuf::from))
                .flatten()
        })
    }

    async fn prepare_layerfs(&self, called: &CodeAgentSpec, call: &mut ToolCall) -> ToolDecision {
        let Some(layerfs) = self.layerfs.as_ref() else {
            return ToolDecision::Proceed;
        };
        if !layerfs.enabled() {
            let session = call.arguments["session"].as_str();
            let recorded_cwd = if let Some(sid) = session {
                self.session_cwd(called.id, sid).await
            } else {
                None
            };
            let explicit_cwd = call.arguments["cwd"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Path::new);
            return match layerfs.guard_when_disabled(
                called.id,
                session,
                recorded_cwd.as_deref(),
                explicit_cwd,
            ) {
                Ok(()) => ToolDecision::Proceed,
                Err(err) => ToolDecision::Deny(err.to_string()),
            };
        }
        if let Some(session) = call.arguments["session"].as_str() {
            let recorded_cwd = self.session_cwd(called.id, session).await;
            return match layerfs
                .prepare_resume_session(called.id, session, recorded_cwd.as_deref())
                .await
            {
                Ok(ws_id) => {
                    let busy = layerfs.acquire_busy(&ws_id);
                    self.in_flight.lock().unwrap().insert(
                        call.id.clone(),
                        InFlightTurn {
                            agent: called.id,
                            workspace_id: ws_id,
                            _busy: busy,
                        },
                    );
                    ToolDecision::Proceed
                }
                Err(err) => ToolDecision::Deny(format!(
                    "LayerFS 工作区续接失败（已阻止直接操作原目录）：{err}"
                )),
            };
        }
        let Some(cwd_str) = call.arguments["cwd"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return ToolDecision::Deny(
                "已启用 LayerFS 工作区隔离，开启新会话必须提供有效的绝对路径 `cwd`（已阻止直接操作原目录）。"
                    .into(),
            );
        };
        let cwd = Path::new(cwd_str);
        if !cwd.is_absolute() {
            return ToolDecision::Deny(format!(
                "已启用 LayerFS 工作区隔离，`cwd` 必须是绝对路径：{cwd_str}"
            ));
        }
        let title = call.arguments["title"].as_str();
        match layerfs.prepare_new_session(cwd, title).await {
            Ok((ws_id, effective_cwd)) => {
                call.arguments["cwd"] = json!(effective_cwd);
                let busy = layerfs.acquire_busy(&ws_id);
                self.in_flight.lock().unwrap().insert(
                    call.id.clone(),
                    InFlightTurn {
                        agent: called.id,
                        workspace_id: ws_id,
                        _busy: busy,
                    },
                );
                ToolDecision::Proceed
            }
            Err(err) => ToolDecision::Deny(format!(
                "LayerFS 工作区准备失败（已阻止直接操作原目录）：{err}"
            )),
        }
    }

    async fn owner_intent(&self, run: &RunContext) -> Result<AgentIntent, BoxError> {
        if is_task(run) && thread(run) != run.tape.name() {
            let entries = self.store.read(thread(run)).await?;
            if !entries.is_empty() {
                let source = task_id(run)
                    .and_then(|id| owner_context::before_task(&entries, id))
                    .unwrap_or(&entries);
                if let Some(intent) = latest_owner_turn(source) {
                    return Ok(intent);
                }
                if source.len() != entries.len()
                    && let Some(intent) = latest_owner_turn(&entries)
                {
                    return Ok(intent);
                }
                return Ok(AgentIntent::default());
            }
        }
        let entries = run.tape.entries().await?;
        if is_task(run) {
            return Ok(latest_task_turn(&entries).unwrap_or_default());
        }
        Ok(latest_owner_turn(&entries).unwrap_or_default())
    }

    fn fallback_excluding(&self, excluded: AgentSet) -> Option<&'static CodeAgentSpec> {
        self.policy
            .enabled()
            .find(|agent| !excluded.contains(agent.id))
    }

    async fn prompt_references_session(
        &self,
        id: CodeAgentId,
        prompt: &str,
    ) -> Result<bool, BoxError> {
        Ok(self.sessions(id).await?.iter().any(|s| {
            s["id"]
                .as_str()
                .is_some_and(|sid| !sid.is_empty() && prompt.contains(sid))
        }))
    }

    async fn session_owner(
        &self,
        called: CodeAgentId,
        session: &str,
    ) -> Result<Option<CodeAgentId>, BoxError> {
        let mut owner = None;
        for agent in self.policy.enabled() {
            let found = match agent.id {
                CodeAgentId::ClaudeCode => {
                    self.claude_code
                        .as_ref()
                        .unwrap()
                        .has_session(session)
                        .await?
                }
                CodeAgentId::Codex => self.codex.as_ref().unwrap().has_session(session).await?,
                CodeAgentId::Dsh => self.dsh.as_ref().unwrap().has_session(session).await?,
            };
            if found {
                // A shared ID is unambiguous when qualified with its tool name.
                if agent.id == called {
                    return Ok(Some(called));
                }
                owner = Some(agent.id);
            }
        }
        Ok(owner)
    }

    pub(crate) async fn sessions(&self, id: CodeAgentId) -> Result<Vec<Value>, BoxError> {
        fn snapshots(items: Vec<impl Serialize>) -> Result<Vec<Value>, BoxError> {
            items
                .into_iter()
                .map(|s| Ok(serde_json::to_value(s)?))
                .collect()
        }
        match (id, &self.claude_code, &self.codex, &self.dsh) {
            (CodeAgentId::ClaudeCode, Some(agent), _, _) => snapshots(agent.sessions().await?),
            (CodeAgentId::Codex, _, Some(agent), _) | (CodeAgentId::Dsh, _, _, Some(agent)) => {
                snapshots(agent.sessions().await?)
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn check_task(&self, run: &RunContext, args: &Value) -> Result<ToolDecision, BoxError> {
        // Timed/delayed/recurring tasks (reminders, periodic checks, etc.) are never blocked
        // upfront; if one later invokes a Code Agent tool, before_tool_call enforces routing.
        let scheduled = args
            .get("at")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            || args.get("delay_minutes").is_some_and(|v| !v.is_null())
            || args.get("every_minutes").is_some_and(|v| !v.is_null());
        if scheduled {
            return Ok(ToolDecision::Proceed);
        }
        let prompt = args["prompt"].as_str().unwrap_or_default();
        let requested = parse_agent_intent(prompt);
        if requested.assigned.is_empty() {
            return Ok(ToolDecision::Proceed);
        }
        let owner = self.owner_intent(run).await?;
        if let Some(named) = owner.assigned.single()
            && self.policy.approval(named).is_none()
            && requested
                .assigned
                .iter()
                .any(|id| self.policy.approval(id).is_some())
        {
            return Ok(disabled(named.spec()));
        }
        for other in requested
            .assigned
            .iter()
            .filter(|id| self.policy.approval(*id).is_some())
        {
            if self.prompt_references_session(other, prompt).await? {
                continue;
            }
            if owner.excluded.contains(other) {
                return Ok(excluded_agent(
                    other.spec(),
                    self.fallback_excluding(owner.excluded),
                ));
            }
            if !owner.assigned.is_empty() && !owner.assigned.contains(other) {
                let target = owner
                    .assigned
                    .iter()
                    .find(|id| self.policy.approval(*id).is_some())
                    .map(CodeAgentId::spec)
                    .unwrap_or_else(|| owner.assigned.iter().next().unwrap().spec());
                return Ok(ToolDecision::Deny(format!(
                    "The owner explicitly requested `{}` ({}), not `{}`. Use `{}` or include an existing {} session ID if continuing one.",
                    target.tool,
                    target.label,
                    other.spec().tool,
                    target.tool,
                    other.spec().label
                )));
            }
            if owner.assigned.is_empty()
                && let Some(default) = self.policy.effective_default()
                && !owner.excluded.contains(default)
                && other != default
            {
                let (other, default) = (other.spec(), default.spec());
                return Ok(ToolDecision::Deny(format!(
                    "The configured default Code Agent is `{}` ({}). The owner did not request `{}`. Use `{}`, or include an existing {} session ID if continuing one.",
                    default.tool, default.label, other.tool, default.tool, other.label
                )));
            }
        }
        Ok(ToolDecision::Proceed)
    }
}

fn disabled(agent: &CodeAgentSpec) -> ToolDecision {
    ToolDecision::Deny(format!(
        "The owner explicitly requested {}, which is disabled in 设置 → Code Agent. Tell the owner and do not substitute another Code Agent.",
        agent.label
    ))
}

fn excluded_agent(agent: &CodeAgentSpec, alternative: Option<&CodeAgentSpec>) -> ToolDecision {
    match alternative {
        Some(alt) => ToolDecision::Deny(format!(
            "The owner explicitly asked not to use {} (`{}`). Use `{}` ({}) instead: check `{}` first, then start new coding sessions with `{}`. Pass `session` only if resuming an existing {} session.",
            agent.label, agent.tool, alt.tool, alt.label, alt.sessions_tool, alt.tool, agent.label
        )),
        None => ToolDecision::Deny(format!(
            "The owner explicitly asked not to use {} (`{}`), and no other enabled Code Agent is available. Do not invoke `{}`; handle this directly or tell the owner.",
            agent.label, agent.tool, agent.tool
        )),
    }
}

fn foreground(agent: &CodeAgentSpec) -> ToolDecision {
    ToolDecision::Deny(format!(
        r#"{} only runs in scheduled tasks because a turn can take many minutes. Before task_create in chat and before {} inside a task, read the multi-turn conversation. If compacted or referring to earlier turns, check transcript_search and transcript_read first. Inspect {} with cwd for repository work, then {{"session": "<id>"}} for each candidate. Compare each initial goal, prior prompts and results, cwd, context_tokens and running status. A "started" turn is interrupted if the session is idle or a newer turn exists. Decide whether to resume or start fresh using all this context. Create a background task with task_create. Give it a self-contained prompt with the owner's requirements, context, constraints, directory or session ID, and how to check the result. Then tell the owner the work has started."#,
        agent.label, agent.tool, agent.sessions_tool
    ))
}

fn wrong_target(reason: &str, target: &CodeAgentSpec, called: &CodeAgentSpec) -> ToolDecision {
    ToolDecision::Deny(format!(
        "{reason} `{}` ({}). Check `{}` first, then start new coding sessions with `{}`. Pass `session` only if resuming an existing {} session.",
        target.tool, target.label, target.sessions_tool, target.tool, called.label
    ))
}

#[async_trait]
impl Hook for CodeAgentDispatcher {
    async fn before_tool_call(
        &self,
        run: &RunContext,
        call: &mut ToolCall,
    ) -> Result<ToolDecision, BoxError> {
        if !is_task(run) && call.name == "task_create" {
            return self.check_task(run, &call.arguments).await;
        }
        let Some(called) = CODE_AGENTS.iter().find(|a| a.tool == call.name) else {
            return Ok(ToolDecision::Proceed);
        };
        if call.arguments["session"]
            .as_str()
            .is_some_and(|s| s.trim().is_empty())
        {
            // The tools distinguish omitted session IDs from empty strings.
            call.arguments["session"] = Value::Null;
        }
        let decision = self.route_agent_call(run, called, call).await?;
        if decision != ToolDecision::Proceed {
            return Ok(decision);
        }
        Ok(self.prepare_layerfs(called, call).await)
    }

    async fn after_tool_call(
        &self,
        _run: &RunContext,
        call: &ToolCall,
        result: &ToolResult,
    ) -> Result<(), BoxError> {
        let Some(turn) = self.in_flight.lock().unwrap().remove(&call.id) else {
            return Ok(());
        };
        let Some(layerfs) = self.layerfs.as_ref().filter(|l| l.enabled()) else {
            return Ok(());
        };
        let session_id = serde_json::from_str::<Value>(&result.content)
            .ok()
            .and_then(|v| v.get("session").and_then(Value::as_str).map(str::to_owned));
        // Hold `turn._busy` until the post-turn durability checkpoint completes.
        layerfs
            .finish_code_agent_turn(&turn.workspace_id, turn.agent, session_id.as_deref())
            .await;
        drop(turn);
        Ok(())
    }
}

impl CodeAgentDispatcher {
    async fn route_agent_call(
        &self,
        run: &RunContext,
        called: &CodeAgentSpec,
        call: &ToolCall,
    ) -> Result<ToolDecision, BoxError> {
        if let Some(session) = call.arguments["session"].as_str() {
            let owner = self.session_owner(called.id, session).await?;
            if is_task(run) {
                if let Some(owner) = owner.filter(|id| *id != called.id) {
                    let agent = owner.spec();
                    return Ok(ToolDecision::Deny(format!(
                        "Session {session} belongs to {}. Resume it via `{}` after checking `{}`.",
                        agent.label, agent.tool, agent.sessions_tool
                    )));
                }
                return Ok(ToolDecision::Proceed);
            }
            if let Some(owner) = owner {
                return Ok(foreground(owner.spec()));
            }
        }
        let intent = self.owner_intent(run).await?;
        if let Some(named) = intent.assigned.single() {
            if self.policy.approval(named).is_none() {
                return Ok(disabled(named.spec()));
            }
            let target = named.spec();
            if !is_task(run) {
                return Ok(foreground(target));
            }
            if target.id != called.id {
                return Ok(wrong_target(
                    "The owner explicitly requested",
                    target,
                    called,
                ));
            }
            return Ok(ToolDecision::Proceed);
        }
        if !intent.assigned.is_empty() {
            let enabled_assigned = intent
                .assigned
                .iter()
                .find(|id| self.policy.approval(*id).is_some());
            let Some(first_enabled) = enabled_assigned else {
                let first = intent.assigned.iter().next().unwrap();
                return Ok(disabled(first.spec()));
            };
            if !intent.assigned.contains(called.id) {
                let target = first_enabled.spec();
                if !is_task(run) {
                    return Ok(foreground(target));
                }
                return Ok(wrong_target(
                    "The owner explicitly requested",
                    target,
                    called,
                ));
            }
            if !is_task(run) {
                return Ok(foreground(called));
            }
            return Ok(ToolDecision::Proceed);
        }
        if intent.excluded.contains(called.id) {
            return Ok(excluded_agent(
                called,
                self.fallback_excluding(intent.excluded),
            ));
        }
        let target = match self.policy.effective_default() {
            Some(default) if !intent.excluded.contains(default) => default.spec(),
            _ => called,
        };
        if !is_task(run) {
            return Ok(foreground(target));
        }
        if target.id != called.id {
            return Ok(wrong_target(
                "The configured default Code Agent is",
                target,
                called,
            ));
        }
        Ok(ToolDecision::Proceed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CodeAgentId::{ClaudeCode, Codex};

    fn intent(assigned: &[CodeAgentId], excluded: &[CodeAgentId]) -> AgentIntent {
        let mut out = AgentIntent::default();
        for &id in excluded {
            out.excluded.insert(id);
        }
        for &id in assigned {
            out.assigned.insert(id);
        }
        out
    }

    #[test]
    fn distinguishes_assignment_negation_and_topic_mentions() {
        let neutral = intent(&[], &[]);
        for (text, expected) in [
            // True explicit assignments (Chinese & English).
            ("让Claude Code看看", intent(&[ClaudeCode], &[])),
            ("请用 Claude Code 修复", intent(&[ClaudeCode], &[])),
            ("请用 Codex 修复", intent(&[Codex], &[])),
            (
                "请用 DeepSeek Harness 修复",
                intent(&[CodeAgentId::Dsh], &[]),
            ),
            ("请用 DSH 修复", intent(&[CodeAgentId::Dsh], &[])),
            ("不要用 DeepSeek Harness", intent(&[], &[CodeAgentId::Dsh])),
            ("DeepSeek Harness 设置页报错", neutral),
            ("帮我用一下 Codex", intent(&[Codex], &[])),
            ("试试 Codex", intent(&[Codex], &[])),
            (
                "Codex，帮我修一下，不要用 Claude Code",
                intent(&[Codex], &[ClaudeCode]),
            ),
            (
                "use claude_code then claude-code",
                intent(&[ClaudeCode], &[]),
            ),
            ("ask CLAUDE", intent(&[ClaudeCode], &[])),
            ("Use codex", intent(&[Codex], &[])),
            ("用Codex改", intent(&[Codex], &[])),
            ("openai CODEX / Codex CLI.", intent(&[Codex], &[])),
            ("Codex", intent(&[Codex], &[])),
            ("Claude Code吧", intent(&[ClaudeCode], &[])),
            ("Codex，帮我修一下这个 bug", intent(&[Codex], &[])),
            ("codex, fix this", intent(&[Codex], &[])),
            ("Claude Code: inspect main.rs", intent(&[ClaudeCode], &[])),
            ("Codex 帮我修一下", intent(&[Codex], &[])),
            ("Fix this bug with Codex", intent(&[Codex], &[])),
            (
                "Solve this issue with Claude Code",
                intent(&[ClaudeCode], &[]),
            ),
            ("请用 Codex 修一下 Codex 的报错", intent(&[Codex], &[])),
            (
                "不要用 Codex，改用 Claude Code",
                intent(&[ClaudeCode], &[Codex]),
            ),
            ("Start a new codex session", intent(&[Codex], &[])),
            ("新开一个 Claude Code 会话", intent(&[ClaudeCode], &[])),
            (
                "先让 Claude Code 写再让 Codex review",
                intent(&[ClaudeCode, Codex], &[]),
            ),
            (
                "用 Claude Code 和 Codex 一起审一下",
                intent(&[ClaudeCode, Codex], &[]),
            ),
            (
                "用Codex，修改 /tmp/cortana-claude-code-wt",
                intent(&[Codex], &[]),
            ),
            ("用Codex改/private/tmp/app/main.py", intent(&[Codex], &[])),
            (
                "用Codex改crates/cortana-claude-code/src/lib.rs",
                intent(&[Codex], &[]),
            ),
            (
                "让Claude看~/projects/cortana-codex/README.md",
                intent(&[ClaudeCode], &[]),
            ),
            (
                "读 claude.ts codex.tsx claude.py codex.toml，用 Claude Code",
                intent(&[ClaudeCode], &[]),
            ),
            (
                "[Desktop reply context. ...]\n> use Claude Code\n[End Desktop reply context]\n用Codex改",
                intent(&[Codex], &[]),
            ),
            // Semantic negations and contrastive directives.
            ("不要用 Codex，修一下这几个问题", intent(&[], &[Codex])),
            (
                "不要用 Codex，帮我修一下 Codex 设置页面",
                intent(&[], &[Codex]),
            ),
            (
                "别用 Claude Code，改用 Codex",
                intent(&[Codex], &[ClaudeCode]),
            ),
            ("Don't use codex, fix these issues", intent(&[], &[Codex])),
            (
                "Use claude code instead of codex",
                intent(&[ClaudeCode], &[Codex]),
            ),
            (
                "别用 Claude Code 和 Codex",
                intent(&[], &[ClaudeCode, Codex]),
            ),
            (
                "don't use claude code or codex",
                intent(&[], &[ClaudeCode, Codex]),
            ),
            ("别用 Codex，算了还是用 Codex", intent(&[Codex], &[])),
            (
                "我不是让 Codex 修，我是让 Claude Code 修",
                intent(&[ClaudeCode], &[Codex]),
            ),
            // Mixed directive + topic mention.
            ("用 Codex 修 Claude Code 设置页面", intent(&[Codex], &[])),
            (
                "让 Claude Code 研究 Codex 为什么报错",
                intent(&[ClaudeCode], &[]),
            ),
            (
                "Use Codex to fix the Claude Code sidebar",
                intent(&[Codex], &[]),
            ),
            (
                "我平时用 Codex，但这次用 Claude Code 修一下",
                intent(&[ClaudeCode], &[]),
            ),
            // Pure topic / object mentions (must stay neutral and follow configured default).
            ("帮我修 Codex 设置页面", neutral),
            ("研究 Codex 为什么报错", neutral),
            ("排查 Claude Code 登录问题", neutral),
            ("Fix the Codex settings page", neutral),
            ("Investigate why Codex fails", neutral),
            ("What is wrong with Codex?", neutral),
            ("There is a bug with Codex", neutral),
            ("Having trouble with Codex", neutral),
            ("把 Claude Code 和 Codex 放在同一个类目下", neutral),
            ("对比一下 Claude Code 和 Codex", neutral),
            ("在设置里启用 Codex", neutral),
            ("启用一下 Codex", neutral),
            ("停用并移除 Codex 配置", neutral),
            ("让 Codex 设置页面居中", neutral),
            ("为什么用 Codex 会报错？", neutral),
            ("怎么用 Claude Code 续接会话？", neutral),
            ("不要删 Codex 的配置", neutral),
            ("Don't edit Codex settings", neutral),
            ("帮我查是不是 Codex 导致的", neutral),
            ("Codex，为什么老是报错？", neutral),
            ("提醒我每天9点看 Codex 发布日志", neutral),
            ("codex_sessions 排序不对", neutral),
            ("cortana-codex-wt 有个冲突", neutral),
            ("MYCODEX codex2 9claude ClaudeX", neutral),
            (
                "CLAUDE.md .claude .codex .claude/ codex.rs codex-sessions.json",
                neutral,
            ),
            ("改一下/private/tmp/cortana-codex-wt，读CLAUDE.md", neutral),
            (
                "https://example.org/search?q=(claude,code);agent=codex",
                neutral,
            ),
            ("更新 .codex/config.toml 和 .claude/settings.json", neutral),
            ("看 /private/tmp/中文目录/codex-notes/a.md", neutral),
            (
                "https://host.invalid/claude?agent=codex C:\\tools\\codex",
                neutral,
            ),
            ("[MCP prompt] use codex\n> user: use Claude Code", neutral),
            ("> use Codex\n继续", neutral),
            (
                "[Desktop reply context.]\nuse Codex\n[End Desktop reply context]\n继续修",
                neutral,
            ),
        ] {
            assert_eq!(parse_agent_intent(text), expected, "{text}");
        }
    }
}
