//! Read the working tree without staging files or modifying the index.

use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::path::Path;

use proc_macro2::{Delimiter, TokenStream, TokenTree};

use super::{Options, checked};
use crate::domain::{FullGitSha, GateKind};
use crate::runner::NullStdinCommand;
use crate::verify_checks;

pub(super) struct Changes {
    pub base: FullGitSha,
    pub paths: BTreeSet<String>,
    pub dirty: bool,
    pub proofs: bool,
}

pub(super) fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = NullStdinCommand::new("git", GateKind::LocalHelper)
        .current_dir(root)
        .args(args)
        .run_output("cannot run git")?;
    checked(&output).map_err(|err| format!("git {}: {err}", args.join(" ")))?;
    String::from_utf8(output.stdout).map_err(|err| err.to_string())
}

pub(super) fn head(root: &Path) -> Result<String, String> {
    git(root, &["rev-parse", "HEAD"]).map(|head| head.trim_end().to_owned())
}

pub(super) fn check_clean(root: &Path) -> Result<(), String> {
    // A staged change and its unstaged inverse cancel out in `git diff HEAD`.
    let status = git(
        root,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    if status.is_empty() {
        return Ok(());
    }
    // Git's own marks also explain renames and conflicts.
    Err(format!("uncommitted changes:\n{}", status.trim_end()))
}

pub(super) fn check_commits(root: &Path, base: &FullGitSha) -> Result<(), String> {
    let range = format!("{}..HEAD", base.as_str());
    let log = git(root, &["log", "--no-show-signature", "--format=%H %s", &range, "--"])?;
    let unfinished: Vec<_> = log
        .lines()
        .filter(|line| {
            let subject =
                line.split_once(' ').map_or("", |(_, subject)| subject.trim_ascii_start());
            crate::commit_msg::is_wip(subject)
                || ["fixup!", "squash!", "amend!"].iter().any(|prefix| subject.starts_with(prefix))
        })
        .collect();
    if unfinished.is_empty() {
        Ok(())
    } else {
        Err(format!("unfinished commits:\n{}", unfinished.join("\n")))
    }
}

pub(super) fn inspect(root: &Path, options: &Options) -> Result<Changes, String> {
    inspect_with(root, options, &mut git)
}

pub(super) type GitRunner<'a> = &'a mut dyn FnMut(&Path, &[&str]) -> Result<String, String>;

pub(super) fn inspect_with(
    root: &Path,
    options: &Options,
    git: GitRunner<'_>,
) -> Result<Changes, String> {
    let revision = if let Some(base) = &options.base {
        git(root, &["rev-parse", "--verify", &format!("{}^{{commit}}", base.as_str())])?
    } else {
        git(root, &["merge-base", "HEAD", "origin/main"])?
    };
    let base = crate::merge_pr::parse_fetched_sha(&revision, "gate base")?;
    if options.base.is_some() {
        // `rev-list` can miscount when commits carry wrong dates.
        if git(root, &["merge-base", "HEAD", base.as_str()])?.trim_end() != base.as_str() {
            return Err(format!(
                "base `{}` is not an ancestor of `HEAD` in the local history",
                base.as_str()
            ));
        }
    }
    let tracked = git(root, &["diff", "--no-renames", "--name-only", "-z", base.as_str(), "--"])?;
    let new = git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let new: BTreeSet<_> = new.split_terminator('\0').collect();
    let paths: BTreeSet<_> =
        tracked.split_terminator('\0').chain(new.iter().copied()).map(str::to_owned).collect();
    let mut proofs = false;
    for path in paths.iter().filter(|path| super::rust_path(path)) {
        let delta = if new.contains(path.as_str()) {
            None
        } else {
            Some(git(
                root,
                &[
                    "--literal-pathspecs",
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--no-renames",
                    "--text",
                    "--unified=0",
                    "--inter-hunk-context=0",
                    base.as_str(),
                    "--",
                    path,
                ],
            )?)
        };
        proofs |= inspect_rust(root, path, delta.as_deref(), options.allow_should_panic)?;
    }
    let dirty =
        !new.is_empty() || !git(root, &["diff", "--name-only", "-z", "HEAD", "--"])?.is_empty();
    Ok(Changes { base, paths, dirty, proofs })
}

// With zero context the new side of each hunk contains only added lines.
pub(super) fn added_lines(header: &str) -> Result<Range<usize>, String> {
    let invalid = || format!("invalid diff hunk {header}");
    let range = header
        .split_ascii_whitespace()
        .nth(2)
        .and_then(|s| s.strip_prefix('+'))
        .ok_or_else(invalid)?;
    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
    let start = start.parse::<usize>().map_err(|_| invalid())?;
    let count = count.parse::<usize>().map_err(|_| invalid())?;
    Ok(start..start.saturating_add(count))
}

pub(super) fn inspect_rust(
    root: &Path,
    path: &str,
    delta: Option<&str>,
    allow_should_panic: bool,
) -> Result<bool, String> {
    let source = match fs::read_to_string(root.join(path)) {
        Ok(source) => source,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && delta.is_some() => String::new(),
        Err(err) => return Err(format!("{path}: {err}")),
    };
    let current =
        Rust::parse(&source, allow_should_panic).map_err(|err| format!("{path}: {err}"))?;
    let (before, origins) = original(&source, delta)?;
    let previous = Rust::parse(&before, allow_should_panic)
        .unwrap_or_else(|_| Rust { proofs: true, uses: BTreeSet::new() });
    for (line, rule, context) in current.uses {
        if !origins.get(line - 1).is_some_and(|old| previous.uses.contains(&(*old, rule, context)))
        {
            return Err(format!("{path}:{line} adds {rule}"));
        }
    }
    Ok(current.proofs || previous.proofs)
}

// Reinsert removed lines to tokenize the base with its own comments and delimiters.
// A zero origin marks an added line, including a line moved by the patch.
fn original(source: &str, delta: Option<&str>) -> Result<(String, Vec<usize>), String> {
    let Some(delta) = delta else {
        return Ok((String::new(), Vec::new()));
    };
    let lines: Vec<_> = source.lines().collect();
    let mut origins = vec![0; lines.len()];
    let mut old = Vec::new();
    let mut next = 0;
    let mut in_hunk = false;
    for line in delta.lines() {
        if line.starts_with("@@ ") {
            let added = added_lines(line)?;
            // For a deletion Git names the preceding line, including zero at BOF.
            let end = if added.is_empty() { added.start } else { added.start.saturating_sub(1) };
            for index in next..end.min(lines.len()) {
                old.push(lines[index]);
                origins[index] = old.len();
            }
            next = end.saturating_add(added.len());
            in_hunk = true;
        } else if in_hunk && let Some(removed) = line.strip_prefix('-') {
            old.push(removed);
        }
    }
    for index in next..lines.len() {
        old.push(lines[index]);
        origins[index] = old.len();
    }
    Ok((old.join("\n"), origins))
}

struct Rust {
    proofs: bool,
    uses: BTreeSet<(usize, &'static str, String)>,
}

impl Rust {
    fn parse(source: &str, allow_should_panic: bool) -> Result<Self, String> {
        let tokens = source.parse::<TokenStream>().map_err(|err| err.to_string())?;
        let mut rust = Self {
            proofs: verify_checks::source_uses_verin_macros(source).unwrap_or(true),
            uses: BTreeSet::new(),
        };
        rust.scan(tokens, allow_should_panic);
        Ok(rust)
    }

    fn scan(&mut self, tokens: TokenStream, allow_should_panic: bool) {
        let mut hash = None;
        let mut tokens = tokens.into_iter().peekable();
        while let Some(token) = tokens.next() {
            match token {
                TokenTree::Group(group)
                    if hash.is_some() && group.delimiter() == Delimiter::Bracket =>
                {
                    let attr = group.stream();
                    if let Some((line, rule)) = forbidden_attr(attr.clone(), allow_should_panic) {
                        // A stationary attribute can be reassigned to a newly inserted item.
                        let owner = if hash == Some('!') {
                            TokenStream::new()
                        } else {
                            tokens
                                .clone()
                                .skip_while(|t| !matches!(t, TokenTree::Ident(_)))
                                .take_while(|t| matches!(t, TokenTree::Ident(_)))
                                .collect()
                        };
                        self.uses.insert((line, rule, format!("{attr} {owner}")));
                    }
                    self.proofs |= matches!(attr.into_iter().next(), Some(TokenTree::Ident(id)) if id == "verifier");
                }
                TokenTree::Group(group) => self.scan(group.stream(), allow_should_panic),
                TokenTree::Ident(id) if id == "unsafe" => {
                    self.uses.insert((id.span().start().line, "unsafe", String::new()));
                }
                TokenTree::Ident(id) if id == "verus" => {
                    self.proofs |=
                        matches!(tokens.peek(), Some(TokenTree::Punct(p)) if p.as_char() == '!');
                }
                TokenTree::Punct(punct)
                    if punct.as_char() == '#' || (hash == Some('#') && punct.as_char() == '!') =>
                {
                    hash = Some(punct.as_char());
                    continue;
                }
                _ => {}
            }
            hash = None;
        }
    }
}

// Only attribute names count. In cfg_attr the first argument is a predicate.
fn forbidden_attr(attr: TokenStream, allow_should_panic: bool) -> Option<(usize, &'static str)> {
    let mut tokens = attr.into_iter();
    let TokenTree::Ident(id) = tokens.next()? else { return None };
    let rule = match verify_checks::unraw_ident(&id).as_str() {
        "unsafe" => "unsafe",
        "ignore" => "ignore",
        "should_panic" if !allow_should_panic => "should_panic",
        "allow" => "allow",
        "coverage" if matches!(tokens.next(), Some(TokenTree::Group(g)) if g.stream().to_string() == "off") => {
            "coverage(off)"
        }
        "cfg_attr" => {
            let TokenTree::Group(args) = tokens.next()? else { return None };
            let args: Vec<_> = args.stream().into_iter().collect();
            return args
                .split(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ','))
                .skip(1)
                .find_map(|arg| forbidden_attr(arg.iter().cloned().collect(), allow_should_panic));
        }
        _ => return None,
    };
    Some((id.span().start().line, rule))
}
