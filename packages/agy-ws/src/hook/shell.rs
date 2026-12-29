//! AST-based shell command analysis backed by `brush-parser`.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use brush_parser::ast::{
    AndOr, AssignmentValue, Command, CommandPrefixOrSuffixItem, CompoundCommand, CompoundList,
    CompoundListItem, ExtendedTestExpr, IoFileRedirectTarget, IoRedirect, RedirectList,
    SeparatorOperator, SimpleCommand, Word,
};
use brush_parser::word::{
    self, Parameter, ParameterExpr, TildeExpr, WordPiece, WordPieceWithSource,
};
use brush_parser::{Parser, ParserOptions};

use super::AccessKind;
use crate::pool::resolve_path_from;

/// Maximum nesting depth when unwrapping `sh -c` / command substitutions.
const MAX_SHELL_UNWRAP_DEPTH: usize = 3;

const JJ_READONLY_CMDS: &[&str] = &[
    "diff",
    "evolog",
    "help",
    "interdiff",
    "log",
    "root",
    "show",
    "st",
    "status",
    "version",
];
const GIT_MUTATING_CMDS: &[&str] = &[
    "add",
    "am",
    "apply",
    "branch",
    "checkout",
    "cherry-pick",
    "clean",
    "commit",
    "config",
    "fetch",
    "filter-branch",
    "gc",
    "init",
    "merge",
    "mv",
    "notes",
    "prune",
    "pull",
    "push",
    "rebase",
    "repack",
    "replace",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "submodule",
    "switch",
    "tag",
    "update-ref",
    "worktree",
];

const JJ_DIR_OPTS: OptSpec<'_> = OptSpec {
    long: &["--repository"],
    short: &["-R"],
};
const JJ_SKIP_OPTS: OptSpec<'_> = OptSpec {
    long: &[
        "--config",
        "--config-file",
        "--color",
        "--at-op",
        "--at-operation",
    ],
    short: &[],
};
const GIT_DIR_OPTS: OptSpec<'_> = OptSpec {
    long: &["--git-dir", "--work-tree"],
    short: &["-C"],
};
const GIT_SKIP_OPTS: OptSpec<'_> = OptSpec {
    long: &[
        "--attr-source",
        "--config-env",
        "--namespace",
        "--super-prefix",
    ],
    short: &["-c"],
};
const ENV_CHDIR_OPTS: OptSpec<'_> = OptSpec {
    long: &["--chdir"],
    short: &["-C"],
};
const ENV_UNSET_OPTS: OptSpec<'_> = OptSpec {
    long: &["--unset"],
    short: &["-u"],
};
const ENV_SPLIT_OPTS: OptSpec<'_> = OptSpec {
    long: &["--split-string"],
    short: &["-S"],
};
const ENV_ARGV0_OPTS: OptSpec<'_> = OptSpec {
    long: &["--argv0"],
    short: &["-a"],
};
const EXEC_OPTS: OptSpec<'_> = OptSpec {
    long: &[],
    short: &["-a"],
};
const NICE_OPTS: OptSpec<'_> = OptSpec {
    long: &["--adjustment"],
    short: &["-n"],
};
const TIMEOUT_OPTS: OptSpec<'_> = OptSpec {
    long: &["--kill-after", "--signal"],
    short: &["-k", "-s"],
};

/// `Break(reason)` denies the command; `Continue(())` allows it.
type Verdict = ControlFlow<String>;

#[derive(Debug, Clone, Copy)]
struct OptSpec<'a> {
    long: &'a [&'a str],
    short: &'a [&'a str],
}

impl OptSpec<'_> {
    const EMPTY: Self = Self {
        long: &[],
        short: &[],
    };

    fn match_at<'a>(&self, tokens: &'a [ParsedWord], idx: usize) -> Option<(&'a str, usize)> {
        let tok = tokens[idx].text.as_str();
        if self.long.contains(&tok) || self.short.contains(&tok) {
            return tokens.get(idx + 1).map(|v| (v.text.as_str(), idx + 2));
        }
        self.long
            .iter()
            .find_map(|f| tok.strip_prefix(f)?.strip_prefix('='))
            .or_else(|| {
                self.short
                    .iter()
                    .find_map(|f| tok.strip_prefix(f).filter(|r| !r.is_empty()))
            })
            .map(|val| (val, idx + 1))
    }
}

#[derive(Debug, Default)]
struct ParsedWord {
    text: String,
    has_expansion: bool,
}

struct Checker<'a> {
    home: &'a Path,
    options: &'a ParserOptions,
    check_access: &'a dyn Fn(&Path, AccessKind) -> Option<String>,
    depth: usize,
}

/// Inspect a shell command string for mutating `jj`/`git` or snapshotting canonical `jj` calls.
pub(super) fn check_shell_command(
    cmd: &str,
    start_dir: &Path,
    home: &Path,
    check_access: &impl Fn(&Path, AccessKind) -> Option<String>,
) -> Option<String> {
    let options = ParserOptions::default();
    let checker = Checker {
        home,
        options: &options,
        check_access,
        depth: 0,
    };
    checker.walk_str(cmd, start_dir).break_value()
}

impl Checker<'_> {
    const fn nested(&self) -> Self {
        Self {
            home: self.home,
            options: self.options,
            check_access: self.check_access,
            depth: self.depth + 1,
        }
    }

    fn walk_str(&self, cmd: &str, start_dir: &Path) -> Verdict {
        if self.depth > MAX_SHELL_UNWRAP_DEPTH {
            return ControlFlow::Continue(());
        }
        let Ok(program) = Parser::new(cmd.as_bytes(), self.options).parse_program() else {
            return self.walk_unparsed_substitutions(cmd, start_dir);
        };
        let mut cur_dir = start_dir.to_path_buf();
        for complete in &program.complete_commands {
            self.walk_list(complete, &mut cur_dir)?;
        }
        ControlFlow::Continue(())
    }

    /// Fallback scanner for bash syntax that `brush-parser` fails to parse (e.g. `[[ -f <(...) ]]`).
    fn walk_unparsed_substitutions(&self, cmd: &str, cur_dir: &Path) -> Verdict {
        let bytes = cmd.as_bytes();
        let mut i = 0;
        let mut in_double = false;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b'#' if !in_double
                    && (i == 0
                        || bytes[i - 1].is_ascii_whitespace()
                        || matches!(bytes[i - 1], b';' | b'&' | b'|' | b'(' | b')')) =>
                {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'\'' if !in_double => {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'\'' {
                        i += 1;
                    }
                    i += 1;
                }
                b'"' => {
                    in_double = !in_double;
                    i += 1;
                }
                b'`' => {
                    let start = i + 1;
                    i = start;
                    while i < bytes.len() && bytes[i] != b'`' {
                        i += if bytes[i] == b'\\' { 2 } else { 1 };
                    }
                    let end = i.min(bytes.len());
                    self.nested().walk_str(&cmd[start..end], cur_dir)?;
                    i = end.saturating_add(1);
                }
                b'$' | b'<' | b'>'
                    if bytes.get(i + 1) == Some(&b'(') && (!in_double || bytes[i] == b'$') =>
                {
                    let start = i + 2;
                    let end = find_matching_paren(bytes, start);
                    self.nested().walk_str(&cmd[start..end], cur_dir)?;
                    i = end.saturating_add(1);
                }
                _ => i += 1,
            }
        }
        ControlFlow::Continue(())
    }

    fn walk_scoped(&self, list: &CompoundList, cur_dir: &Path) -> Verdict {
        self.walk_list(list, &mut cur_dir.to_path_buf())
    }

    fn walk_list(&self, list: &CompoundList, cur_dir: &mut PathBuf) -> Verdict {
        for CompoundListItem(and_or, sep) in &list.0 {
            let mut bg_dir;
            let dir = match sep {
                SeparatorOperator::Async => {
                    bg_dir = cur_dir.clone();
                    &mut bg_dir
                }
                SeparatorOperator::Sequence => cur_dir,
            };
            let pipelines = std::iter::once(&and_or.first).chain(and_or.additional.iter().map(
                |item| match item {
                    AndOr::And(p) | AndOr::Or(p) => p,
                },
            ));
            for pipeline in pipelines {
                if let [only] = pipeline.seq.as_slice() {
                    self.walk_command(only, dir)?;
                } else {
                    let mut piped_scripts: Vec<String> = Vec::new();
                    for cmd in &pipeline.seq {
                        if self.is_shell_stage(cmd, dir) {
                            for script in &piped_scripts {
                                self.nested().walk_str(script, dir)?;
                            }
                        } else {
                            self.collect_stdin_scripts(cmd, dir, &mut piped_scripts)?;
                        }
                        // Pipeline stages run in subshells, so `cd` does not escape.
                        self.walk_command(cmd, &mut dir.clone())?;
                    }
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn walk_command(&self, cmd: &Command, cur_dir: &mut PathBuf) -> Verdict {
        match cmd {
            Command::Simple(simple) => self.walk_simple(simple, cur_dir),
            Command::Function(func) => self.walk_compound(&func.body.0, &mut cur_dir.clone()),
            Command::Compound(compound, redirects) => {
                if let Some(RedirectList(items)) = redirects {
                    for r in items {
                        self.walk_redirect(r, cur_dir)?;
                    }
                }
                self.walk_compound(compound, cur_dir)
            }
        }
    }

    fn merge_branch_dirs(&self, cur_dir: &mut PathBuf, base_dir: &Path, branches: &[PathBuf]) {
        if let Some(dir) = branches
            .iter()
            .find(|d| (self.check_access)(d, AccessKind::Mutate).is_some())
        {
            cur_dir.clone_from(dir);
            return;
        }
        if let Some(dir) = branches.iter().find(|d| d.as_path() != base_dir) {
            cur_dir.clone_from(dir);
        }
    }

    fn walk_compound(&self, compound: &CompoundCommand, cur_dir: &mut PathBuf) -> Verdict {
        match compound {
            CompoundCommand::Subshell(sub) => self.walk_scoped(&sub.list, cur_dir),
            CompoundCommand::BraceGroup(bg) => self.walk_list(&bg.list, cur_dir),
            CompoundCommand::IfClause(ic) => {
                self.walk_list(&ic.condition, cur_dir)?;
                let base_dir = cur_dir.clone();
                let mut branches = Vec::new();
                let mut then_dir = base_dir.clone();
                self.walk_list(&ic.then, &mut then_dir)?;
                branches.push(then_dir);
                let mut cond_dir = base_dir.clone();
                for clause in ic.elses.iter().flatten() {
                    if let Some(cond) = &clause.condition {
                        self.walk_list(cond, &mut cond_dir)?;
                    }
                    let mut body_dir = cond_dir.clone();
                    self.walk_list(&clause.body, &mut body_dir)?;
                    branches.push(body_dir);
                }
                branches.push(cond_dir);
                self.merge_branch_dirs(cur_dir, &base_dir, &branches);
                ControlFlow::Continue(())
            }
            CompoundCommand::ForClause(fc) => {
                for w in fc.values.iter().flatten() {
                    self.parse_word(w, cur_dir)?;
                }
                self.walk_list(&fc.body.list, cur_dir)
            }
            CompoundCommand::ArithmeticForClause(afc) => {
                for expr in [&afc.initializer, &afc.condition, &afc.updater]
                    .into_iter()
                    .flatten()
                {
                    self.walk_word_str(&expr.value, cur_dir)?;
                }
                self.walk_list(&afc.body.list, cur_dir)
            }
            CompoundCommand::WhileClause(wc) | CompoundCommand::UntilClause(wc) => {
                self.walk_list(&wc.0, cur_dir)?;
                self.walk_list(&wc.1.list, cur_dir)
            }
            CompoundCommand::CaseClause(cc) => {
                self.parse_word(&cc.value, cur_dir)?;
                let base_dir = cur_dir.clone();
                let mut branches = Vec::new();
                for item in &cc.cases {
                    for pat in &item.patterns {
                        self.parse_word(pat, &base_dir)?;
                    }
                    if let Some(cmd) = &item.cmd {
                        let mut arm_dir = base_dir.clone();
                        self.walk_list(cmd, &mut arm_dir)?;
                        branches.push(arm_dir);
                    }
                }
                self.merge_branch_dirs(cur_dir, &base_dir, &branches);
                ControlFlow::Continue(())
            }
            CompoundCommand::Coprocess(cp) => self.walk_command(&cp.body, &mut cur_dir.clone()),
            CompoundCommand::Arithmetic(arith) => self.walk_word_str(&arith.expr.value, cur_dir),
            CompoundCommand::ExtendedTest(ext) => self.walk_extended_test(&ext.expr, cur_dir),
        }
    }

    fn walk_extended_test_word(&self, word: &Word, cur_dir: &Path) -> Verdict {
        if let Some(inner) = word
            .value
            .strip_prefix("<(")
            .or_else(|| word.value.strip_prefix(">("))
            .and_then(|s| s.strip_suffix(')'))
        {
            self.nested().walk_str(inner, cur_dir)?;
        }
        self.parse_word(word, cur_dir)?;
        ControlFlow::Continue(())
    }

    fn walk_extended_test(&self, expr: &ExtendedTestExpr, cur_dir: &Path) -> Verdict {
        match expr {
            ExtendedTestExpr::And(l, r) | ExtendedTestExpr::Or(l, r) => {
                self.walk_extended_test(l, cur_dir)?;
                self.walk_extended_test(r, cur_dir)
            }
            ExtendedTestExpr::Not(e) | ExtendedTestExpr::Parenthesized(e) => {
                self.walk_extended_test(e, cur_dir)
            }
            ExtendedTestExpr::UnaryTest(_, w) => self.walk_extended_test_word(w, cur_dir),
            ExtendedTestExpr::BinaryTest(_, l, r) => {
                self.walk_extended_test_word(l, cur_dir)?;
                self.walk_extended_test_word(r, cur_dir)
            }
        }
    }

    fn walk_word_str(&self, raw: &str, cur_dir: &Path) -> Verdict {
        if self.depth > MAX_SHELL_UNWRAP_DEPTH {
            return ControlFlow::Continue(());
        }
        if let Ok(pieces) = word::parse(raw, self.options) {
            self.nested()
                .collect_pieces(&pieces, &mut ParsedWord::default(), cur_dir)?;
        }
        ControlFlow::Continue(())
    }

    fn walk_parameter(&self, param: &Parameter, cur_dir: &Path) -> Verdict {
        match param {
            Parameter::NamedWithIndex { index, .. } => self.walk_word_str(index, cur_dir),
            Parameter::Positional(_)
            | Parameter::Special(_)
            | Parameter::Named(_)
            | Parameter::NamedWithAllIndices { .. } => ControlFlow::Continue(()),
        }
    }

    fn walk_parameter_expr(&self, expr: &ParameterExpr, cur_dir: &Path) -> Verdict {
        match expr {
            ParameterExpr::Parameter { parameter, .. }
            | ParameterExpr::ParameterLength { parameter, .. }
            | ParameterExpr::Transform { parameter, .. } => self.walk_parameter(parameter, cur_dir),
            ParameterExpr::UseDefaultValues {
                parameter,
                default_value: opt,
                ..
            }
            | ParameterExpr::AssignDefaultValues {
                parameter,
                default_value: opt,
                ..
            }
            | ParameterExpr::IndicateErrorIfNullOrUnset {
                parameter,
                error_message: opt,
                ..
            }
            | ParameterExpr::UseAlternativeValue {
                parameter,
                alternative_value: opt,
                ..
            }
            | ParameterExpr::RemoveSmallestSuffixPattern {
                parameter,
                pattern: opt,
                ..
            }
            | ParameterExpr::RemoveLargestSuffixPattern {
                parameter,
                pattern: opt,
                ..
            }
            | ParameterExpr::RemoveSmallestPrefixPattern {
                parameter,
                pattern: opt,
                ..
            }
            | ParameterExpr::RemoveLargestPrefixPattern {
                parameter,
                pattern: opt,
                ..
            }
            | ParameterExpr::UppercaseFirstChar {
                parameter,
                pattern: opt,
                ..
            }
            | ParameterExpr::UppercasePattern {
                parameter,
                pattern: opt,
                ..
            }
            | ParameterExpr::LowercaseFirstChar {
                parameter,
                pattern: opt,
                ..
            }
            | ParameterExpr::LowercasePattern {
                parameter,
                pattern: opt,
                ..
            } => {
                self.walk_parameter(parameter, cur_dir)?;
                if let Some(s) = opt {
                    self.walk_word_str(s, cur_dir)?;
                }
                ControlFlow::Continue(())
            }
            ParameterExpr::Substring {
                parameter,
                offset,
                length,
                ..
            } => {
                self.walk_parameter(parameter, cur_dir)?;
                self.walk_word_str(&offset.value, cur_dir)?;
                if let Some(l) = length {
                    self.walk_word_str(&l.value, cur_dir)?;
                }
                ControlFlow::Continue(())
            }
            ParameterExpr::ReplaceSubstring {
                parameter,
                pattern,
                replacement,
                ..
            } => {
                self.walk_parameter(parameter, cur_dir)?;
                self.walk_word_str(pattern, cur_dir)?;
                if let Some(r) = replacement {
                    self.walk_word_str(r, cur_dir)?;
                }
                ControlFlow::Continue(())
            }
            ParameterExpr::VariableNames { .. } | ParameterExpr::MemberKeys { .. } => {
                ControlFlow::Continue(())
            }
        }
    }

    fn walk_redirect(&self, redir: &IoRedirect, cur_dir: &Path) -> Verdict {
        match redir {
            IoRedirect::File(
                _,
                _,
                IoFileRedirectTarget::Filename(w) | IoFileRedirectTarget::Duplicate(w),
            )
            | IoRedirect::HereString(_, w)
            | IoRedirect::OutputAndError(w, _) => {
                self.parse_word(w, cur_dir)?;
                ControlFlow::Continue(())
            }
            IoRedirect::File(_, _, IoFileRedirectTarget::ProcessSubstitution(_, sub)) => {
                self.walk_scoped(&sub.list, cur_dir)
            }
            IoRedirect::HereDocument(_, doc) if doc.requires_expansion => {
                self.parse_word(&doc.doc, cur_dir)?;
                ControlFlow::Continue(())
            }
            IoRedirect::File(_, _, IoFileRedirectTarget::Fd(_)) | IoRedirect::HereDocument(..) => {
                ControlFlow::Continue(())
            }
        }
    }

    fn inspect_value(&self, value: &AssignmentValue, cur_dir: &Path) -> Verdict {
        match value {
            AssignmentValue::Scalar(w) => {
                self.parse_word(w, cur_dir)?;
            }
            AssignmentValue::Array(items) => {
                for (k, v) in items {
                    if let Some(key) = k {
                        self.parse_word(key, cur_dir)?;
                    }
                    self.parse_word(v, cur_dir)?;
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn parse_word(&self, word: &Word, cur_dir: &Path) -> ControlFlow<String, ParsedWord> {
        let mut parsed = ParsedWord::default();
        if let Ok(pieces) = word::parse(&word.value, self.options) {
            self.collect_pieces(&pieces, &mut parsed, cur_dir)?;
        } else {
            parsed.text.push_str(&word.value);
        }
        ControlFlow::Continue(parsed)
    }

    fn collect_pieces(
        &self,
        pieces: &[WordPieceWithSource],
        out: &mut ParsedWord,
        cur_dir: &Path,
    ) -> Verdict {
        for item in pieces {
            match &item.piece {
                WordPiece::Text(s)
                | WordPiece::SingleQuotedText(s)
                | WordPiece::AnsiCQuotedText(s) => out.text.push_str(s),
                WordPiece::EscapeSequence(s) => {
                    out.text.push_str(s.strip_prefix('\\').unwrap_or(s));
                }
                WordPiece::DoubleQuotedSequence(inner)
                | WordPiece::GettextDoubleQuotedSequence(inner) => {
                    self.collect_pieces(inner, out, cur_dir)?;
                }
                WordPiece::TildeExpansion(TildeExpr::Home) => out.text.push('~'),
                WordPiece::CommandSubstitution(inner)
                | WordPiece::BackquotedCommandSubstitution(inner) => {
                    out.has_expansion = true;
                    self.nested().walk_str(inner, cur_dir)?;
                }
                WordPiece::ParameterExpansion(expr) => {
                    out.has_expansion = true;
                    self.walk_parameter_expr(expr, cur_dir)?;
                }
                WordPiece::ArithmeticExpression(expr) => {
                    out.has_expansion = true;
                    self.walk_word_str(&expr.value, cur_dir)?;
                }
                WordPiece::TildeExpansion(_) => out.has_expansion = true,
            }
        }
        ControlFlow::Continue(())
    }

    fn collect_redirect_stdin(
        &self,
        redir: &IoRedirect,
        cur_dir: &Path,
        out: &mut Vec<String>,
    ) -> Verdict {
        match redir {
            IoRedirect::HereDocument(_, doc) => out.push(doc.doc.value.clone()),
            IoRedirect::HereString(_, w) => {
                let parsed = self.parse_word(w, cur_dir)?;
                out.push(parsed.text);
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn collect_stdin_scripts(
        &self,
        cmd: &Command,
        cur_dir: &Path,
        out: &mut Vec<String>,
    ) -> Verdict {
        match cmd {
            Command::Simple(simple) => {
                for item in simple
                    .prefix
                    .iter()
                    .flat_map(|p| &p.0)
                    .chain(simple.suffix.iter().flat_map(|s| &s.0))
                {
                    if let CommandPrefixOrSuffixItem::IoRedirect(r) = item {
                        self.collect_redirect_stdin(r, cur_dir, out)?;
                    }
                }
            }
            Command::Compound(_, Some(RedirectList(items))) => {
                for r in items {
                    self.collect_redirect_stdin(r, cur_dir, out)?;
                }
            }
            Command::Compound(_, None) | Command::Function(_) => {}
        }
        ControlFlow::Continue(())
    }

    fn is_shell_stage(&self, cmd: &Command, cur_dir: &Path) -> bool {
        let Command::Simple(simple) = cmd else {
            return false;
        };
        let mut tokens = Vec::new();
        if let Some(word) = &simple.word_or_name {
            let Ok(parsed) = self.parse_word_text_only(word) else {
                return false;
            };
            tokens.push(parsed);
        }
        for item in simple.suffix.iter().flat_map(|s| &s.0) {
            if let CommandPrefixOrSuffixItem::Word(w) = item
                && let Ok(parsed) = self.parse_word_text_only(w)
            {
                tokens.push(parsed);
            }
        }
        let wrapped = strip_command_wrappers(&tokens, cur_dir, self.home, None, None);
        wrapped
            .rest
            .first()
            .is_some_and(|w| is_shell_binary(prog_basename(&w.text)))
    }

    fn parse_word_text_only(&self, word: &Word) -> Result<ParsedWord, ()> {
        let mut parsed = ParsedWord::default();
        if let Ok(pieces) = word::parse(&word.value, self.options) {
            for item in &pieces {
                match &item.piece {
                    WordPiece::Text(s)
                    | WordPiece::SingleQuotedText(s)
                    | WordPiece::AnsiCQuotedText(s) => parsed.text.push_str(s),
                    WordPiece::EscapeSequence(s) => {
                        parsed.text.push_str(s.strip_prefix('\\').unwrap_or(s));
                    }
                    WordPiece::TildeExpansion(TildeExpr::Home) => parsed.text.push('~'),
                    _ => return Err(()),
                }
            }
        } else {
            parsed.text.push_str(&word.value);
        }
        Ok(parsed)
    }

    fn check_git_invocation(
        &self,
        rest: &[ParsedWord],
        seg_dir: &Path,
        git_dir_env: Option<&str>,
        git_work_tree_env: Option<&str>,
    ) -> Verdict {
        let (target, pos) =
            scan_vcs_command(rest, seg_dir, self.home, GIT_DIR_OPTS, GIT_SKIP_OPTS, 1);
        if pos.first().is_some_and(|s| GIT_MUTATING_CMDS.contains(s)) {
            let both_env = git_dir_env.is_some() && git_work_tree_env.is_some();
            let candidates = (!both_env).then_some(target.clone()).into_iter().chain(
                [git_dir_env, git_work_tree_env]
                    .into_iter()
                    .flatten()
                    .map(|p| resolve_path_from(p, &target, self.home)),
            );
            for candidate in candidates {
                if let Some(reason) = (self.check_access)(&candidate, AccessKind::Mutate) {
                    return ControlFlow::Break(reason);
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn walk_simple(&self, simple: &SimpleCommand, cur_dir: &mut PathBuf) -> Verdict {
        let mut tokens = Vec::new();
        let mut prefix_git_dir = None;
        let mut prefix_git_work_tree = None;
        let mut stdin_scripts = Vec::new();
        for item in simple.prefix.iter().flat_map(|p| &p.0) {
            self.collect_simple_item(
                item,
                true,
                cur_dir,
                &mut tokens,
                &mut prefix_git_dir,
                &mut prefix_git_work_tree,
                &mut stdin_scripts,
            )?;
        }
        if let Some(word) = &simple.word_or_name {
            tokens.push(self.parse_word(word, cur_dir)?);
        }
        for item in simple.suffix.iter().flat_map(|s| &s.0) {
            self.collect_simple_item(
                item,
                false,
                cur_dir,
                &mut tokens,
                &mut prefix_git_dir,
                &mut prefix_git_work_tree,
                &mut stdin_scripts,
            )?;
        }

        let wrapped = strip_command_wrappers(
            &tokens,
            cur_dir,
            self.home,
            prefix_git_dir.as_deref(),
            prefix_git_work_tree.as_deref(),
        );
        for split_script in wrapped.split_scripts {
            self.nested().walk_str(split_script, &wrapped.dir)?;
        }
        let git_dir_env = wrapped.git_dir;
        let git_work_tree_env = wrapped.git_work_tree;
        let Some(first) = wrapped.rest.first() else {
            return ControlFlow::Continue(());
        };
        let rest = wrapped.rest;
        let seg_dir = wrapped.dir;
        let prog = prog_basename(&first.text);
        match prog {
            "cd" | "pushd" => {
                if let Some(dest) = parse_chdir_dest(prog, rest) {
                    match dest {
                        ChdirDest::Home => *cur_dir = self.home.to_path_buf(),
                        ChdirDest::Path(raw) => {
                            *cur_dir = resolve_path_from(raw, &seg_dir, self.home);
                        }
                    }
                }
                ControlFlow::Continue(())
            }
            "eval" => {
                let mut args = rest.iter().skip(1).peekable();
                if args.peek().is_some_and(|w| w.text == "--") {
                    args.next();
                }
                let script = args.map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                if !script.is_empty() {
                    self.nested().walk_str(&script, &seg_dir)?;
                }
                ControlFlow::Continue(())
            }
            "sh" | "bash" | "zsh" | "dash" => {
                if let Some(inner) = extract_shell_c_script(rest) {
                    self.nested().walk_str(inner, &seg_dir)?;
                }
                for script in &stdin_scripts {
                    self.nested().walk_str(script, &seg_dir)?;
                }
                ControlFlow::Continue(())
            }
            "jj" => {
                let (target, pos) =
                    scan_vcs_command(rest, &seg_dir, self.home, JJ_DIR_OPTS, JJ_SKIP_OPTS, 3);
                if !is_jj_readonly(&pos) {
                    if let Some(reason) = (self.check_access)(&target, AccessKind::Mutate) {
                        return ControlFlow::Break(reason);
                    }
                } else if jj_snapshots_working_copy(&pos)
                    && !has_jj_flag(rest, "--ignore-working-copy")
                    && !has_jj_flag(rest, "--help")
                    && !has_jj_flag(rest, "-h")
                    && let Some(reason) = (self.check_access)(&target, AccessKind::ReadOnlyJj)
                {
                    return ControlFlow::Break(reason);
                }
                ControlFlow::Continue(())
            }
            "git" => self.check_git_invocation(rest, &seg_dir, git_dir_env, git_work_tree_env),
            _ => ControlFlow::Continue(()),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal accumulator helper for simple command items"
    )]
    fn collect_simple_item(
        &self,
        item: &CommandPrefixOrSuffixItem,
        in_prefix: bool,
        cur_dir: &Path,
        tokens: &mut Vec<ParsedWord>,
        prefix_git_dir: &mut Option<String>,
        prefix_git_work_tree: &mut Option<String>,
        stdin_scripts: &mut Vec<String>,
    ) -> Verdict {
        match item {
            CommandPrefixOrSuffixItem::IoRedirect(r) => {
                self.collect_redirect_stdin(r, cur_dir, stdin_scripts)?;
                self.walk_redirect(r, cur_dir)
            }
            CommandPrefixOrSuffixItem::ProcessSubstitution(_, sub) => {
                self.walk_scoped(&sub.list, cur_dir)
            }
            CommandPrefixOrSuffixItem::Word(w) => {
                tokens.push(self.parse_word(w, cur_dir)?);
                ControlFlow::Continue(())
            }
            CommandPrefixOrSuffixItem::AssignmentWord(assign, w) => {
                self.inspect_value(&assign.value, cur_dir)?;
                let parsed = self.parse_word(w, cur_dir)?;
                if in_prefix {
                    if let Some((name, val)) = parsed.text.split_once('=') {
                        match name {
                            "GIT_DIR" => *prefix_git_dir = Some(val.to_owned()),
                            "GIT_WORK_TREE" => *prefix_git_work_tree = Some(val.to_owned()),
                            _ => {}
                        }
                    }
                } else {
                    tokens.push(parsed);
                }
                ControlFlow::Continue(())
            }
        }
    }
}

fn is_jj_readonly(pos: &[&str]) -> bool {
    match pos {
        [] => true,
        [cmd, ..] if JJ_READONLY_CMDS.contains(cmd) => true,
        ["git", "remote", third, ..] => *third == "list",
        [a, b, ..] => matches!(
            (*a, *b),
            ("bookmark" | "file" | "sparse" | "tag" | "workspace", "list")
                | ("config", "get" | "list" | "path")
                | ("file", "annotate" | "show")
                | ("git", "remote")
                | ("op" | "operation", "diff" | "log" | "show")
                | ("workspace", "root")
        ),
        [_] => false,
    }
}

fn jj_snapshots_working_copy(pos: &[&str]) -> bool {
    !matches!(pos, [] | ["help" | "version", ..] | ["config", "path", ..])
}

fn has_jj_flag(tokens: &[ParsedWord], flag: &str) -> bool {
    for tok in tokens.iter().skip(1) {
        if tok.text == "--" {
            return false;
        }
        if tok.text == flag {
            return true;
        }
    }
    false
}

const fn find_matching_paren(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if !in_single => {
                i += 2;
                continue;
            }
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'(' if !in_single && !in_double => depth += 1,
            b')' if !in_single && !in_double => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

fn prog_basename(tok: &str) -> &str {
    Path::new(tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tok)
}

fn is_shell_binary(prog: &str) -> bool {
    matches!(prog, "sh" | "bash" | "zsh" | "dash")
}

enum ChdirDest<'a> {
    Home,
    Path(&'a str),
}

fn parse_chdir_dest<'a>(prog: &str, rest: &'a [ParsedWord]) -> Option<ChdirDest<'a>> {
    let mut i = 1;
    while i < rest.len() {
        let tok = rest[i].text.as_str();
        if tok == "--" {
            i += 1;
            break;
        }
        if tok == "-" || !tok.starts_with('-') {
            break;
        }
        if prog == "pushd" && tok[1..].contains('n') {
            return None;
        }
        if tok[1..]
            .bytes()
            .all(|b| matches!(b, b'P' | b'L' | b'e' | b'@'))
        {
            i += 1;
        } else {
            return None;
        }
    }
    match rest.get(i) {
        None if prog == "cd" => Some(ChdirDest::Home),
        Some(dest)
            if !dest.has_expansion && dest.text != "-" && !dest.text.contains(['*', '?', '[']) =>
        {
            Some(ChdirDest::Path(&dest.text))
        }
        _ => None,
    }
}

struct WrapperResult<'a> {
    dir: PathBuf,
    rest: &'a [ParsedWord],
    split_scripts: Vec<&'a str>,
    git_dir: Option<&'a str>,
    git_work_tree: Option<&'a str>,
}

fn strip_command_wrappers<'a>(
    tokens: &'a [ParsedWord],
    cur_dir: &Path,
    home: &Path,
    init_git_dir: Option<&'a str>,
    init_git_work_tree: Option<&'a str>,
) -> WrapperResult<'a> {
    let mut dir = cur_dir.to_path_buf();
    let mut split_scripts = Vec::new();
    let mut git_dir = init_git_dir;
    let mut git_work_tree = init_git_work_tree;
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].text.as_str();
        if let Some((name, val)) = split_env_assignment(tok) {
            match name {
                "GIT_DIR" => git_dir = Some(val),
                "GIT_WORK_TREE" => git_work_tree = Some(val),
                _ => {}
            }
            i += 1;
            continue;
        }
        let prog = prog_basename(tok);
        if prog == "env" {
            i += 1;
            while i < tokens.len() {
                let arg = tokens[i].text.as_str();
                if arg == "--" {
                    i += 1;
                    break;
                }
                if let Some((d, next)) = ENV_CHDIR_OPTS.match_at(tokens, i) {
                    dir = resolve_path_from(d, &dir, home);
                    i = next;
                } else if let Some((name, next)) = ENV_UNSET_OPTS.match_at(tokens, i) {
                    match name {
                        "GIT_DIR" => git_dir = None,
                        "GIT_WORK_TREE" => git_work_tree = None,
                        _ => {}
                    }
                    i = next;
                } else if let Some((script, next)) = ENV_SPLIT_OPTS.match_at(tokens, i) {
                    split_scripts.push(script);
                    i = next;
                } else if let Some((_, next)) = ENV_ARGV0_OPTS.match_at(tokens, i) {
                    i = next;
                } else if let Some((name, val)) = split_env_assignment(arg) {
                    match name {
                        "GIT_DIR" => git_dir = Some(val),
                        "GIT_WORK_TREE" => git_work_tree = Some(val),
                        _ => {}
                    }
                    i += 1;
                } else if arg.starts_with('-') {
                    i += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        let (opts, skip_duration) = match prog {
            "command" | "nohup" => (OptSpec::EMPTY, false),
            "exec" => (EXEC_OPTS, false),
            "nice" => (NICE_OPTS, false),
            "timeout" => (TIMEOUT_OPTS, true),
            _ => break,
        };
        i += 1;
        while i < tokens.len() && tokens[i].text.starts_with('-') {
            if tokens[i].text == "--" {
                i += 1;
                break;
            }
            i = opts.match_at(tokens, i).map_or(i + 1, |(_, next)| next);
        }
        if skip_duration && i < tokens.len() {
            i += 1; // Skip duration argument.
        }
    }
    WrapperResult {
        dir,
        rest: &tokens[i..],
        split_scripts,
        git_dir,
        git_work_tree,
    }
}

fn split_env_assignment(tok: &str) -> Option<(&str, &str)> {
    let (name, val) = tok.split_once('=')?;
    let mut bytes = name.bytes();
    (bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then_some((name, val))
}

fn scan_vcs_command<'a>(
    tokens: &'a [ParsedWord],
    cur_dir: &Path,
    home: &Path,
    dir_opts: OptSpec<'_>,
    skip_opts: OptSpec<'_>,
    max_pos: usize,
) -> (PathBuf, Vec<&'a str>) {
    let mut target = cur_dir.to_path_buf();
    let mut pos = Vec::new();
    let mut i = 1;
    let mut end_opts = false;
    while i < tokens.len() && pos.len() < max_pos {
        let tok = tokens[i].text.as_str();
        if !end_opts {
            if tok == "--" {
                end_opts = true;
                i += 1;
                continue;
            }
            if let Some((d, next)) = dir_opts.match_at(tokens, i) {
                target = resolve_path_from(d, &target, home);
                i = next;
                continue;
            }
            if let Some((_, next)) = skip_opts.match_at(tokens, i) {
                i = next;
                continue;
            }
            if tok.starts_with('-') {
                i += 1;
                continue;
            }
        }
        pos.push(tok);
        i += 1;
    }
    (target, pos)
}

fn extract_shell_c_script(tokens: &[ParsedWord]) -> Option<&str> {
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i].text.as_str();
        if tok == "--" || !tok.starts_with(['-', '+']) {
            return None;
        }
        if matches!(tok, "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file") {
            i += 2;
        } else if tok.starts_with("--") {
            i += 1;
        } else {
            let skip_args = tok[1..]
                .bytes()
                .filter(|&b| matches!(b, b'o' | b'O'))
                .count();
            if tok.starts_with('-') && tok[1..].contains('c') {
                let mut next = i + 1 + skip_args;
                if tokens.get(next).is_some_and(|w| w.text == "--") {
                    next += 1;
                }
                return tokens.get(next).map(|w| w.text.as_str());
            }
            i += 1 + skip_args;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deny_canonical(cmd: &str, start_dir: &str) -> Option<String> {
        let check = |p: &Path, access: AccessKind| {
            p.starts_with("/ws/repo").then(|| match access {
                AccessKind::Mutate => "denied canonical".to_owned(),
                AccessKind::ReadOnlyJj => "pass --ignore-working-copy".to_owned(),
            })
        };
        check_shell_command(cmd, Path::new(start_dir), Path::new("/home/u"), &check)
    }

    #[test]
    fn handles_redirections_comments_and_subshell_scoping() {
        assert!(deny_canonical("2>/dev/null jj new", "/ws/repo").is_some());
        assert!(deny_canonical("cd /ws/repo && jj --ignore-working-copy st 2>&1", "/ws").is_none());
        assert!(deny_canonical("cd /ws/repo && jj st 2>&1", "/ws").is_some());
        assert!(deny_canonical("cd /ws/repo && jj help", "/ws").is_none());
        assert!(deny_canonical("cd /ws/repo && jj st --help", "/ws").is_none());
        assert!(deny_canonical("cd /ws/repo && jj new 2>&1", "/ws").is_some());
        assert!(deny_canonical("echo hi # && jj new", "/ws/repo").is_none());
        assert!(
            deny_canonical(
                "(cd /ws/repo && jj --ignore-working-copy st) && jj new",
                "/ws/slot-1"
            )
            .is_none()
        );
        assert!(deny_canonical("cd /ws/repo & jj new", "/ws/slot-1").is_none());
    }

    #[test]
    fn unwraps_substitutions_shell_flags_and_git_options() {
        assert!(deny_canonical("echo `cd /ws/repo && jj new`", "/ws/slot-1").is_some());
        assert!(deny_canonical("echo \"$(cd /ws/repo && jj new)\"", "/ws/slot-1").is_some());
        assert!(deny_canonical("bash -euo pipefail -c 'cd /ws/repo && jj new'", "/ws").is_some());
        assert!(deny_canonical("bash --login -xc 'cd /ws/repo && jj new'", "/ws").is_some());
        assert!(deny_canonical("bash -c -- 'cd /ws/repo && jj new'", "/ws").is_some());
        assert!(
            deny_canonical("bash --rcfile /dev/null -c 'cd /ws/repo && jj new'", "/ws").is_some()
        );
        assert!(
            deny_canonical(
                "bash -oo pipefail nounset -c 'cd /ws/repo && jj new'",
                "/ws"
            )
            .is_some()
        );
        assert!(deny_canonical("git --namespace foo -C /ws/repo commit -m x", "/ws").is_some());
    }

    #[test]
    fn inspects_extended_test_arithmetic_and_parameter_expansions() {
        assert!(deny_canonical("[[ $(cd /ws/repo && jj new) == x ]]", "/ws/slot-1").is_some());
        assert!(deny_canonical("[[ -f <(cd /ws/repo && jj new) ]]", "/ws/slot-1").is_some());
        assert!(deny_canonical("(( $(cd /ws/repo && jj new) ))", "/ws/slot-1").is_some());
        assert!(
            deny_canonical(
                "for ((i=$(cd /ws/repo && jj new); i<1; i++)); do :; done",
                "/ws/slot-1"
            )
            .is_some()
        );
        assert!(deny_canonical("echo $(( $(cd /ws/repo && jj new) + 1 ))", "/ws/slot-1").is_some());
        assert!(deny_canonical("echo ${x:-$(cd /ws/repo && jj new)}", "/ws/slot-1").is_some());
        assert!(deny_canonical("echo \"${x:-$(cd /ws/repo && jj new)}\"", "/ws/slot-1").is_some());
        assert!(deny_canonical("echo ${a[$(cd /ws/repo && jj new)]}", "/ws/slot-1").is_some());
    }

    #[test]
    fn propagates_cd_through_current_shell_compound_commands() {
        assert!(deny_canonical("if cd /ws/repo; then :; fi; jj new", "/ws/slot-1").is_some());
        assert!(
            deny_canonical(
                "if cd /ws/repo && false; then :; else jj new; fi",
                "/ws/slot-1"
            )
            .is_some()
        );
        assert!(deny_canonical("if true; then\ncd /ws/repo\nfi\njj new", "/ws/slot-1").is_some());
        assert!(
            deny_canonical("for x in 1; do\ncd /ws/repo\ndone\njj new", "/ws/slot-1").is_some()
        );
        assert!(
            deny_canonical(
                "while true; do\ncd /ws/repo\nbreak\ndone\njj new",
                "/ws/slot-1"
            )
            .is_some()
        );
        assert!(
            deny_canonical("case x in x)\ncd /ws/repo\n;;\nesac\njj new", "/ws/slot-1").is_some()
        );
        assert!(
            deny_canonical(
                "if true; then :; fi; jj --ignore-working-copy st",
                "/ws/repo"
            )
            .is_none()
        );
    }

    #[test]
    fn blocks_all_eight_audited_shell_bypasses() {
        // 1. Expanded GIT_MUTATING_CMDS and --attr-source.
        for sub in [
            "branch -D main",
            "tag v1",
            "config core.bare true",
            "fetch origin",
            "update-ref refs/heads/main HEAD",
            "worktree add /tmp/x",
            "gc",
            "prune",
            "repack",
            "notes add -m x",
            "replace a b",
            "submodule update",
            "filter-branch",
            "init",
        ] {
            let cmd = format!("git -C /ws/repo {sub}");
            assert!(
                deny_canonical(&cmd, "/ws/slot-1").is_some(),
                "expected deny for {cmd}"
            );
        }
        assert!(
            deny_canonical("git --attr-source HEAD commit -m x", "/ws/repo").is_some(),
            "--attr-source must be skipped as an option with argument"
        );

        // 2. Chained -C resolves relative to previous -C target.
        assert!(deny_canonical("git -C /ws -C repo commit -m x", "/tmp").is_some());
        assert!(deny_canonical("jj -R /ws -R repo new", "/tmp").is_some());

        // 3. GIT_DIR and GIT_WORK_TREE environment overrides.
        assert!(deny_canonical("GIT_DIR=/ws/repo/.git git commit -m x", "/ws/slot-1").is_some());
        assert!(deny_canonical("GIT_WORK_TREE=/ws/repo git checkout -- .", "/ws/slot-1").is_some());
        assert!(
            deny_canonical("env GIT_DIR=/ws/repo/.git git commit -m x", "/ws/slot-1").is_some()
        );
        assert!(
            deny_canonical(
                "GIT_DIR=/ws/slot-1/.git GIT_WORK_TREE=/ws/slot-1 git commit -m x",
                "/ws/repo"
            )
            .is_none()
        );
        assert!(
            deny_canonical(
                "GIT_DIR=/ws/repo/.git env -u GIT_DIR git commit -m x",
                "/ws/slot-1"
            )
            .is_none()
        );

        // 4. cd -P / -L / -- and pushd (while respecting pushd -n).
        assert!(deny_canonical("cd -P /ws/repo && jj new", "/ws/slot-1").is_some());
        assert!(deny_canonical("cd -L -- /ws/repo && jj new", "/ws/slot-1").is_some());
        assert!(deny_canonical("pushd /ws/repo && jj new", "/ws/slot-1").is_some());
        assert!(deny_canonical("pushd -n /ws/repo && jj new", "/ws/slot-1").is_none());

        // 5. env -S / -a and exec -a.
        assert!(deny_canonical("env -S 'jj -R /ws/repo new'", "/ws/slot-1").is_some());
        assert!(deny_canonical("env -a mygit git -C /ws/repo commit -m x", "/ws/slot-1").is_some());
        assert!(
            deny_canonical("exec -a mygit git -C /ws/repo commit -m x", "/ws/slot-1").is_some()
        );

        // 6. `#` comments containing apostrophes inside unparsed fallback scanner.
        assert!(
            deny_canonical(
                "if [[ ; then\n# don't break quote tracking\necho $(cd /ws/repo && jj new)",
                "/ws/slot-1"
            )
            .is_some()
        );

        // 7. Quoted/unquoted heredocs directly on shells and piped into shells.
        assert!(deny_canonical("bash <<'EOF'\ncd /ws/repo && jj new\nEOF", "/ws/slot-1").is_some());
        assert!(
            deny_canonical("cat <<'EOF' | sh\ncd /ws/repo && jj new\nEOF", "/ws/slot-1").is_some()
        );
        assert!(deny_canonical("bash <<< 'cd /ws/repo && jj new'", "/ws/slot-1").is_some());

        // 8. eval.
        assert!(deny_canonical("eval 'cd /ws/repo && jj new'", "/ws/slot-1").is_some());
        assert!(deny_canonical("eval -- cd /ws/repo '&&' jj new", "/ws/slot-1").is_some());
    }
}
