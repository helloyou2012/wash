//! AST to shell-source pretty printer, used by `declare -f` / `type` to show
//! function definitions.

use crate::ast::*;

pub fn unparse_command(cmd: &Command) -> String {
    match cmd {
        Command::Simple(s) => unparse_simple(s),
        Command::FunctionDef { name, body, redirects, .. } => {
            let mut out = format!("{} () {}", name, unparse_command(body));
            for r in redirects {
                out.push(' ');
                out.push_str(&unparse_redirect(r));
            }
            out
        }
        Command::Compound { kind, redirects, .. } => {
            let mut out = unparse_compound(kind);
            for r in redirects {
                out.push(' ');
                out.push_str(&unparse_redirect(r));
            }
            out
        }
    }
}

fn unparse_simple(s: &SimpleCommand) -> String {
    let mut parts: Vec<String> = Vec::new();
    for a in &s.assignments {
        let mut text = a.name.clone();
        if let Some(idx) = &a.index {
            text.push('[');
            text.push_str(idx);
            text.push(']');
        }
        if a.append {
            text.push('+');
        }
        text.push('=');
        match &a.value {
            AssignmentValue::Scalar(w) => text.push_str(&w.raw),
            AssignmentValue::Array(words) => {
                text.push('(');
                text.push_str(&words.iter().map(|w| w.raw.clone()).collect::<Vec<_>>().join(" "));
                text.push(')');
            }
        }
        parts.push(text);
    }
    for w in &s.words {
        parts.push(w.raw.clone());
    }
    for r in &s.redirects {
        parts.push(unparse_redirect(r));
    }
    parts.join(" ")
}

fn redir_op_str(op: RedirOp) -> &'static str {
    match op {
        RedirOp::Less => "<",
        RedirOp::Great => ">",
        RedirOp::DGreat => ">>",
        RedirOp::LessGreat => "<>",
        RedirOp::Clobber => ">|",
        RedirOp::GreatAnd => ">&",
        RedirOp::LessAnd => "<&",
        RedirOp::AndGreat => "&>",
        RedirOp::AndDGreat => "&>>",
        RedirOp::HereDoc => "<<",
        RedirOp::HereDocStrip => "<<-",
        RedirOp::HereString => "<<<",
    }
}

fn unparse_redirect(r: &Redirect) -> String {
    let mut out = String::new();
    if let Some(fd) = r.fd {
        out.push_str(&fd.to_string());
    }
    out.push_str(redir_op_str(r.op));
    out.push_str(&r.target.raw);
    out
}

fn unparse_compound(kind: &CompoundCommand) -> String {
    match kind {
        CompoundCommand::BraceGroup(list) => format!("{{ {}; }}", unparse_list(list)),
        CompoundCommand::Subshell(list) => format!("( {} )", unparse_list(list)),
        CompoundCommand::If { branches, else_body } => {
            let mut out = String::new();
            for (i, (cond, body)) in branches.iter().enumerate() {
                out.push_str(if i == 0 { "if " } else { "elif " });
                out.push_str(&unparse_list(cond));
                out.push_str("; then ");
                out.push_str(&unparse_list(body));
                out.push_str("; ");
            }
            if let Some(eb) = else_body {
                out.push_str("else ");
                out.push_str(&unparse_list(eb));
                out.push_str("; ");
            }
            out.push_str("fi");
            out
        }
        CompoundCommand::For { var, words, body } => {
            let mut out = format!("for {}", var);
            if let Some(ws) = words {
                out.push_str(" in");
                for w in ws {
                    out.push(' ');
                    out.push_str(&w.raw);
                }
            }
            out.push_str("; do ");
            out.push_str(&unparse_list(body));
            out.push_str("; done");
            out
        }
        CompoundCommand::CFor { init, cond, step, body } => format!(
            "for (( {}; {}; {} )); do {}; done",
            init,
            cond,
            step,
            unparse_list(body)
        ),
        CompoundCommand::Select { var, words, body } => {
            let mut out = format!("select {}", var);
            if let Some(ws) = words {
                out.push_str(" in");
                for w in ws {
                    out.push(' ');
                    out.push_str(&w.raw);
                }
            }
            out.push_str("; do ");
            out.push_str(&unparse_list(body));
            out.push_str("; done");
            out
        }
        CompoundCommand::While { until, cond, body } => format!(
            "{} {}; do {}; done",
            if *until { "until" } else { "while" },
            unparse_list(cond),
            unparse_list(body)
        ),
        CompoundCommand::Case { word, arms } => {
            let mut out = format!("case {} in ", word.raw);
            for arm in arms {
                out.push_str(
                    &arm.patterns
                        .iter()
                        .map(|p| p.raw.clone())
                        .collect::<Vec<_>>()
                        .join("|"),
                );
                out.push_str(") ");
                out.push_str(&unparse_list(&arm.body));
                out.push_str(match arm.terminator {
                    CaseTerminator::Break => " ;; ",
                    CaseTerminator::FallThrough => " ;& ",
                    CaseTerminator::ContinueMatch => " ;;& ",
                });
            }
            out.push_str("esac");
            out
        }
        CompoundCommand::Arithmetic(raw) => format!("(( {} ))", raw.trim()),
        CompoundCommand::Cond(expr) => format!("[[ {} ]]", unparse_cond(expr)),
    }
}

fn unparse_cond(expr: &CondExpr) -> String {
    match expr {
        CondExpr::Word(w) => w.raw.clone(),
        CondExpr::Not(inner) => format!("! {}", unparse_cond(inner)),
        CondExpr::And(l, r) => format!("{} && {}", unparse_cond(l), unparse_cond(r)),
        CondExpr::Or(l, r) => format!("{} || {}", unparse_cond(l), unparse_cond(r)),
        CondExpr::Unary { op, operand } => format!("{} {}", op, operand.raw),
        CondExpr::Binary { left, op, right } => format!("{} {} {}", left.raw, op, right.raw),
    }
}

pub fn unparse_list(list: &List) -> String {
    list.items
        .iter()
        .map(|item| {
            let mut s = unparse_and_or(&item.and_or);
            if item.background {
                s.push_str(" &");
            }
            s
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn unparse_and_or(and_or: &AndOr) -> String {
    let mut out = unparse_pipeline(&and_or.first);
    for (op, p) in &and_or.rest {
        out.push_str(match op {
            AndOrOp::And => " && ",
            AndOrOp::Or => " || ",
        });
        out.push_str(&unparse_pipeline(p));
    }
    out
}

fn unparse_pipeline(p: &Pipeline) -> String {
    let mut out = String::new();
    if p.negated {
        out.push_str("! ");
    }
    if let Some(style) = p.timed {
        out.push_str(match style {
            TimeStyle::Default => "time ",
            TimeStyle::Posix => "time -p ",
        });
    }
    out.push_str(
        &p.commands
            .iter()
            .map(unparse_command)
            .collect::<Vec<_>>()
            .join(" | "),
    );
    out
}
