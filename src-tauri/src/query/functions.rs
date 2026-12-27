//! 各引擎常用内置函数的签名表（聚合、字符串、日期、转换、窗口等）。
//!
//! 只做纯查表：补全详情、签名提示和悬停都从这里取。表里没有的函数返回 None，
//! 不猜参数；目录里的用户函数只按名字参与补全，没有参数信息时不显示签名提示。

use super::complete::{self, Tok};

/// 一个内置函数的签名。params 里用方括号标出可省略的参数；variadic 表示最后一个参数可以重复。
/// bare 表示调用时不写括号（如 current_date），不弹签名提示。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FunctionSig {
    pub name: &'static str,
    pub params: &'static [&'static str],
    pub variadic: bool,
    pub returns: &'static str,
    pub bare: bool,
}

pub(crate) const fn f(name: &'static str, params: &'static [&'static str], returns: &'static str) -> FunctionSig {
    FunctionSig { name, params, variadic: false, returns, bare: false }
}

pub(crate) const fn v(name: &'static str, params: &'static [&'static str], returns: &'static str) -> FunctionSig {
    FunctionSig { name, params, variadic: true, returns, bare: false }
}

pub(crate) const fn b(name: &'static str, returns: &'static str) -> FunctionSig {
    FunctionSig { name, params: &[], variadic: false, returns, bare: true }
}

/// 引擎的签名表由适配器提供；未知引擎为空。
fn table(engine: &str) -> &'static [FunctionSig] {
    crate::adapters::query::syntax_named(engine).map(|syntax| syntax.functions()).unwrap_or(&[])
}

/// 这个引擎签名表里的全部函数名，按字母排序。未知引擎为空。
pub fn names(engine: &str) -> Vec<&'static str> {
    let mut list: Vec<&'static str> = table(engine).iter().map(|sig| sig.name).collect();
    list.sort_unstable();
    list.dedup();
    list
}

/// 按名字（大小写不敏感）查签名；表里没有返回 None。
pub fn lookup(engine: &str, name: &str) -> Option<&'static FunctionSig> {
    table(engine).iter().find(|sig| sig.name.eq_ignore_ascii_case(name))
}

/// 写了括号才会调用的函数才有签名提示；不写括号的（current_date）和未知函数都没有。
pub fn call_signature(engine: &str, name: &str) -> Option<&'static FunctionSig> {
    lookup(engine, name).filter(|sig| !sig.bare)
}

impl FunctionSig {
    /// 参数列表文本，可变参数在末尾加 “, …”。
    pub fn params_text(&self) -> String {
        let mut text = self.params.join(", ");
        if self.variadic {
            text.push_str(", …");
        }
        text
    }

    /// 一行签名：`name(params) → returns`；不写括号的函数是 `name → returns`。
    pub fn text(&self) -> String {
        if self.bare {
            format!("{} → {}", self.name, self.returns)
        } else {
            format!("{}({}) → {}", self.name, self.params_text(), self.returns)
        }
    }

    /// 第 argument 个实参（从 0 开始）对应的形参下标。可变参数停在最后一个；
    /// 超出固定参数个数或函数没有参数时为 None。
    pub fn active_param(&self, argument: usize) -> Option<usize> {
        if self.params.is_empty() {
            return None;
        }
        if argument < self.params.len() {
            return Some(argument);
        }
        if self.variadic {
            Some(self.params.len() - 1)
        } else {
            None
        }
    }
}

/// 光标所在的函数调用：函数名、左括号的字节偏移、当前是第几个实参（从 0 开始）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallContext {
    pub name: String,
    pub open: usize,
    pub argument: usize,
}

/// 从光标往回找还没闭合的左括号，括号前紧跟函数名时给出调用上下文。
/// 实参序号按这对括号内顶层的逗号计数；字符串、注释、引用标识符和内层括号里的逗号都不算。
/// 光标在字符串或注释里、在括号外、或者括号前不是名字时为 None。
pub fn call_context(text: &str, cursor: usize) -> Option<CallContext> {
    let mut cursor = cursor.min(text.len());
    while cursor > 0 && !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let start = complete::statement_start(text, cursor);
    let head = &text[start..cursor];
    let (tokens, open) = complete::tokens(head);
    if open {
        return None;
    }
    let mut depth = 0usize;
    let mut commas = 0usize;
    for (index, token) in tokens.iter().enumerate().rev() {
        if token.word {
            continue;
        }
        match token.text.as_str() {
            ")" => depth += 1,
            "(" if depth > 0 => depth -= 1,
            "(" => return call_name(&tokens, index).map(|name| CallContext { name, open: start + token.start, argument: commas }),
            "," if depth == 0 => commas += 1,
            _ => {}
        }
    }
    None
}

fn call_name(tokens: &[Tok], open: usize) -> Option<String> {
    let before = tokens.get(open.checked_sub(1)?)?;
    if !before.word || before.quoted || before.end != tokens[open].start {
        return None;
    }
    Some(before.text.clone())
}
