//! Reading the question an agent is waiting on off its screen, and turning an answer
//! (`2`, `yes`, an option's text) into the keys that pick it.
//!
//! Agents ask in two shapes. The common one is a numbered menu with a cursor — Claude
//! Code's and Codex's permission prompts, Claude's multiple-choice questions, a
//! folder-trust dialog:
//!
//! ```text
//!  Do you want to proceed?
//!  ❯ 1. Yes
//!    2. Yes, and don't ask again for rm commands in /repo
//!    3. No, and tell Claude what to do differently (esc)
//! ```
//!
//! Some menus aren't numbered — Claude Code's folder-trust dialog, shown before an
//! agent in a folder it hasn't seen does anything else:
//!
//! ```text
//!  ❯ No, exit
//!    Yes, I trust this folder
//!
//!  Enter to confirm · Esc to cancel
//! ```
//!
//! Those are read by column instead: the options are the lines aligned with the cursor
//! line's label, numbered 1… in order. Grok draws radio buttons, its cursor only a
//! highlight plain text doesn't carry, and picks an option the moment its key is typed:
//!
//! ```text
//!  ┃  1 (○) Yes, and don't ask again for anything (always-approve mode)
//!  ┃  2 (●) Yes, proceed
//!  ┃  3 (○) No, reject (type to add feedback)
//!
//!  1/3:select  │  Tab:next option  │  Ctrl+c:cancel
//! ```
//!
//! The other shape is a plain `[y/N]` line. A
//! numbered list alone is not a menu — an agent echoes a numbered prompt it was sent,
//! and answers in numbered lists — so a menu also needs a cursor on one of its options,
//! numbering that runs from 1, a selection hint (`Esc to cancel`, `Enter to select`,
//! `(esc)`, …) and to sit at the bottom of the screen, where a prompt waiting for an
//! answer is drawn. Claude Code also blocks mid-turn on optionless notices — account
//! and gateway announcements that continue on Enter and cancel on Esc, with no options
//! and no cursor:
//!
//! ```text
//!  We're changing auto mode to no longer charge for classifier requests.
//!
//!  Enter to continue · Esc to cancel
//! ```
//!
//! Those are recognized by the hint pair alone, and only while it is the screen's last
//! word-bearing line: while an agent works or sits idle its own footer is drawn below
//! anything echoed, so echoed text can't wear the signature. Pure functions over screen
//! lines, so the heuristics are tested directly.

use serde::{Deserialize, Serialize};

/// Glyphs agents draw before the highlighted option.
const CURSORS: &[char] = &['❯', '›', '>', '▶', '►', '→', '▸', '➤'];
/// Phrases a selection menu prints and an agent's own output rarely does. Each is
/// matched lowercased; `esc to interrupt` (an agent at work) is deliberately absent.
const MENU_HINTS: &[&str] = &[
    "(esc)",
    "esc to cancel",
    "esc to exit",
    "esc to go back",
    "enter to select",
    "enter to confirm",
    "enter to continue",
    "enter continue",
    "press enter",
    "to navigate",
    "↑/↓",
    ":select",
    "enter:submit",
];
/// How many screen lines from the bottom a prompt is looked for in.
const WINDOW: usize = 40;
/// Lines that may separate two options (an option's description, a divider).
const MAX_GAP: usize = 6;
/// A menu's last option must be among this many non-empty lines at the bottom.
const NEAR_BOTTOM: usize = 12;
/// An unnumbered menu's selection hint must be among this many non-empty lines below
/// its last option: with no numbering to go by, a hint further off (or none) leaves a
/// multi-line message echoed after a `❯` looking just like one.
const BARE_HINT_WITHIN: usize = 3;
/// What a [`Prompt`] with no options blocks on: an optionless notice is one only when
/// an Enter-*continuing* hint and an Esc-canceling one share its last word-bearing line
/// (`Enter to continue · Esc to cancel`). Only continuation phrasing qualifies — a
/// `confirm`/`select` hint implies an option the cursor sits on, and if the menu shapes
/// above failed to read it, pressing its Enter would pick that option blind (Claude's
/// trust dialog: "No, exit").
const ENTER_HINTS: &[&str] = &["enter to continue"];
const ESC_HINTS: &[&str] = &["esc to cancel", "esc to exit", "esc to go back", "(esc)"];

/// A question on an agent's screen.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    /// The line that asks it (`Do you want to proceed?`), when one could be found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// A menu's options, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Choice>,
    /// A `[y/n]` line rather than a menu: answered by typing `y` or `n`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub yes_no: bool,
    /// Typing an option's number picks it (Grok's radio menus), so no cursor to steer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub keyed: bool,
    /// The key of a keyed menu's free-text row (Grok's `z (○) Type your answer here`),
    /// which opens an editor for an answer none of the choices give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_in: Option<String>,
    /// An optionless notice that blocks on Enter (continue) or Esc (cancel) —
    /// answered by continuing, never by typed text. See the module docs.
    #[serde(default, skip_serializing_if = "is_false")]
    pub notice: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One option of a menu.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub n: u32,
    pub label: String,
    /// The cursor is on it — what Enter alone would pick.
    #[serde(default, skip_serializing_if = "is_false")]
    pub selected: bool,
}

/// What answering takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Move the cursor `moves` options (negative: up), then press Enter.
    Select { moves: i32, choice: Choice },
    /// Type the choice's number, which picks it.
    Press(Choice),
    /// Press a keyed menu's free-text key, type this text, then press Enter.
    WriteIn { key: String, text: String },
    /// Type this text, then press Enter.
    Type(String),
    /// Press Enter on a notice: its continue action, the only one mmux automates
    /// (cancelling is a guess at Esc — send that with `mmux keys` if wanted).
    Continue,
}

/// The prompt at the bottom of `lines` (the visible screen, top to bottom), if any.
pub fn parse(lines: &[String]) -> Option<Prompt> {
    let rows: Vec<(usize, &str)> = lines.iter().map(|l| unbox(l)).collect();
    let end = rows.iter().rposition(|(_, l)| !l.is_empty())?;
    let rows = &rows[end.saturating_sub(WINDOW - 1)..=end];
    let lines: Vec<&str> = rows.iter().map(|&(_, l)| l).collect();
    menu(&lines)
        .or_else(|| radio_menu(&lines))
        .or_else(|| bare_menu(rows))
        .or_else(|| yes_no(&lines))
        .or_else(|| notice(&lines))
}

/// A row with any box border stripped (`│ text │`), trimmed, and the column its text
/// starts at — what lines an unnumbered menu's options up.
fn unbox(line: &str) -> (usize, &str) {
    let borders: &[char] = &['│', '┃', '║'];
    let text = line
        .trim_start()
        .trim_start_matches(borders)
        .trim_start()
        .trim_end()
        .trim_end_matches(borders)
        .trim_end();
    let indent = line[..line.len()
        - line
            .trim_start_matches(|c: char| c.is_whitespace() || borders.contains(&c))
            .len()]
        .chars()
        .count();
    (indent, text)
}

/// `❯ 2. Yes, and…` → `(true, 2, "Yes, and…")`.
fn option(line: &str) -> Option<(bool, u32, &str)> {
    let (selected, rest) = match line.strip_prefix(CURSORS) {
        Some(rest) => (true, rest.trim_start()),
        None => (false, line),
    };
    let digits = rest.find(|c: char| !c.is_ascii_digit())?;
    if digits == 0 || digits > 2 {
        return None;
    }
    let n: u32 = rest[..digits].parse().ok()?;
    let after = rest[digits..].strip_prefix(['.', ')'])?;
    if !after.starts_with(' ') {
        return None;
    }
    let label = after.trim();
    (!label.is_empty()).then_some((selected, n, label))
}

fn menu(lines: &[&str]) -> Option<Prompt> {
    let opts: Vec<Option<(bool, u32, &str)>> = lines.iter().map(|l| option(l)).collect();
    let cursor = opts
        .iter()
        .rposition(|o| o.is_some_and(|(sel, _, _)| sel))?;
    let (_, k, _) = opts[cursor]?;
    // Walk out from the cursor while the numbering stays consecutive.
    let mut found = vec![cursor];
    for (step, mut expect) in [(-1i64, k.checked_sub(1)), (1, k.checked_add(1))] {
        let mut i = cursor as i64;
        let mut gap = 0;
        while let Some(want) = expect.filter(|&n| n >= 1) {
            i += step;
            let Some(o) = usize::try_from(i).ok().and_then(|i| opts.get(i)) else {
                break;
            };
            match o {
                Some((_, n, _)) if *n == want => {
                    found.push(i as usize);
                    gap = 0;
                    expect = if step < 0 {
                        want.checked_sub(1)
                    } else {
                        want.checked_add(1)
                    };
                }
                Some(_) => break,
                None => {
                    gap += 1;
                    if gap > MAX_GAP {
                        break;
                    }
                }
            }
        }
    }
    found.sort_unstable();
    let (first, last) = (*found.first()?, *found.last()?);
    if found.len() < 2 || opts[first]?.1 != 1 {
        return None;
    }
    let below = lines[last + 1..].iter().filter(|l| !l.is_empty()).count();
    if below >= NEAR_BOTTOM {
        return None;
    }
    let tail = lines[first..].join("\n").to_lowercase();
    if !MENU_HINTS.iter().any(|h| tail.contains(h)) {
        return None;
    }
    let choices = found
        .iter()
        .filter_map(|&i| opts[i])
        .map(|(selected, n, label)| Choice {
            n,
            label: label.to_string(),
            selected,
        })
        .collect();
    Some(Prompt {
        question: question_above(&lines[..first]),
        choices,
        yes_no: false,
        keyed: false,
        write_in: None,
        notice: false,
    })
}

/// Grok's radio menu (see the module docs): `N (○) label` lines, `●` on the one Enter
/// would pick, numbered from 1 near the bottom with a selection hint below. A free-text
/// row keyed by a letter (`z (○) Type your answer here`) is left out.
fn radio_menu(lines: &[&str]) -> Option<Prompt> {
    let radio = |line: &str| -> Option<(bool, Option<u32>, String)> {
        let (key, rest) = line.split_once(' ')?;
        let (selected, label) = match rest.split_once(") ")? {
            ("(●", label) => (true, label),
            ("(○", label) => (false, label),
            _ => return None,
        };
        let short = key.len() <= 2 && key.chars().all(|c| c.is_ascii_alphanumeric());
        // The description column after a wide gap, and the scrollbar, aren't the label.
        let label = label
            .split("  ")
            .next()?
            .trim_end_matches(['█', '▐', '▌', ' ']);
        (short && !label.is_empty()).then(|| (selected, key.parse().ok(), label.to_string()))
    };
    let last = lines.iter().rposition(|l| radio(l).is_some())?;
    let mut found = Vec::new();
    let mut write_in = None;
    let mut gap = 0;
    for i in (0..=last).rev() {
        match radio(lines[i]) {
            Some((selected, Some(n), label)) => {
                found.push((i, Choice { n, label, selected }));
                gap = 0;
            }
            Some(_) => {
                write_in = lines[i].split_once(' ').map(|(key, _)| key.to_string());
                gap = 0;
            }
            None if gap < MAX_GAP => gap += 1,
            None => break,
        }
    }
    found.reverse();
    let first = found.first()?.0;
    // From 1 and rising, but not always every number: Grok 1.0.122 leaves a key out
    // (`1`, `3`, `4`, `5`) when a row it would belong to isn't offered.
    let numbered = found.first().is_some_and(|(_, c)| c.n == 1)
        && found.windows(2).all(|w| w[0].1.n < w[1].1.n);
    if found.len() < 2 || !numbered {
        return None;
    }
    let below: Vec<&str> = lines[last + 1..]
        .iter()
        .copied()
        .filter(|l| !l.is_empty())
        .collect();
    let hint = below.iter().any(|l| {
        let l = l.to_lowercase();
        MENU_HINTS.iter().any(|h| l.contains(h))
    });
    if below.len() >= NEAR_BOTTOM || !hint {
        return None;
    }
    // A permission dialog has no question line: it names the tool call (`› Run tests`)
    // over the command (`│ cargo test`), then a scope hint.
    let above = &lines[..first];
    let titled = above.iter().rposition(|l| l.starts_with('›')).map(|t| {
        let title = above[t].trim_start_matches('›').trim();
        match above.get(t + 1).and_then(|l| l.strip_prefix('│')) {
            Some(cmd) => format!("{title}: {}", cmd.trim()),
            None => title.to_string(),
        }
    });
    let question = above
        .iter()
        .rev()
        .take(8)
        .find(|l| l.ends_with('?'))
        .map(|l| l.to_string())
        .or(titled)
        .or_else(|| question_above(above));
    Some(Prompt {
        question,
        choices: found.into_iter().map(|(_, c)| c).collect(),
        yes_no: false,
        keyed: true,
        write_in,
        notice: false,
    })
}

/// A menu without numbers (see the module docs): a cursor line, the lines lined up
/// with its label above and below it (a deeper-indented description between them is
/// skipped), and a selection hint right under the last one.
fn bare_menu(rows: &[(usize, &str)]) -> Option<Prompt> {
    // An option's label: text that starts with a letter or digit and isn't the hint.
    let label = |text: &str| {
        let lower = text.to_lowercase();
        text.starts_with(char::is_alphanumeric) && !MENU_HINTS.iter().any(|h| lower.contains(h))
    };
    let (cursor, col) = rows
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, &(indent, text))| {
            let rest = text.strip_prefix(CURSORS)?;
            let name = rest.trim_start();
            (rest.starts_with(' ') && label(name) && option(text).is_none())
                .then(|| (i, indent + text.chars().count() - name.chars().count()))
        })?;
    let mut found = vec![cursor];
    for step in [-1i64, 1] {
        let mut i = cursor as i64 + step;
        while let Some(&(indent, text)) = usize::try_from(i).ok().and_then(|i| rows.get(i)) {
            match () {
                _ if text.is_empty() || indent < col => break,
                _ if indent > col => {}
                _ if label(text) => found.push(i as usize),
                _ => break,
            }
            i += step;
        }
    }
    found.sort_unstable();
    let (first, last) = (*found.first()?, *found.last()?);
    if found.len() < 2 {
        return None;
    }
    let below: Vec<&str> = rows[last + 1..]
        .iter()
        .map(|&(_, l)| l)
        .filter(|l| !l.is_empty())
        .collect();
    if below.len() >= NEAR_BOTTOM {
        return None;
    }
    let hint = below.iter().take(BARE_HINT_WITHIN).any(|l| {
        let l = l.to_lowercase();
        MENU_HINTS.iter().any(|h| l.contains(h))
    });
    if !hint {
        return None;
    }
    let choices = found
        .iter()
        .zip(1..)
        .map(|(&i, n)| {
            let text = rows[i].1;
            Choice {
                n,
                label: text.trim_start_matches(CURSORS).trim().to_string(),
                selected: i == cursor,
            }
        })
        .collect();
    let above: Vec<&str> = rows[..first].iter().map(|&(_, l)| l).collect();
    Some(Prompt {
        question: question_above(&above),
        choices,
        yes_no: false,
        keyed: false,
        write_in: None,
        notice: false,
    })
}

/// The line asking the question: the nearest one above the options ending in `?`
/// (Codex puts the command between its question and the menu), else the nearest one
/// with a question in it, up to its `?` (a question wrapped into the paragraph after
/// it, as in Claude's trust dialog), else the nearest non-empty one that isn't just a
/// border.
fn question_above(lines: &[&str]) -> Option<String> {
    let text: Vec<&str> = lines
        .iter()
        .rev()
        .copied()
        .filter(|l| l.chars().any(char::is_alphanumeric))
        .take(8)
        .collect();
    let asked = || text.iter().find_map(|l| l.find("? ").map(|at| &l[..=at]));
    text.iter()
        .find(|l| l.ends_with('?'))
        .copied()
        .or_else(asked)
        .or(text.first().copied())
        .map(str::to_string)
}

fn yes_no(lines: &[&str]) -> Option<Prompt> {
    let marks = ["(y/n)", "[y/n]", "(yes/no)", "[yes/no]", "y/n?"];
    lines
        .iter()
        .rev()
        .filter(|l| !l.is_empty())
        .take(2)
        .find(|l| {
            let l = l.to_lowercase();
            marks.iter().any(|m| l.contains(m))
        })
        .map(|l| Prompt {
            question: Some(l.to_string()),
            choices: Vec::new(),
            yes_no: true,
            keyed: false,
            write_in: None,
            notice: false,
        })
}

/// Claude Code's optionless notice (see the module docs): a modal that blocks the turn
/// on Enter (continue) or Esc (cancel), drawn over the input box with no options and no
/// cursor. Signed by the hint pair on the screen's last word-bearing line — the one
/// place neither an echo nor a quiet agent can wear it, since the agent draws its own
/// footer below everything while working or idle, and dialogs with options are read by
/// the shapes above. Borders and blank rows may sit below the hint.
fn notice(lines: &[&str]) -> Option<Prompt> {
    let at = lines
        .iter()
        .rposition(|l| l.chars().any(char::is_alphanumeric))?;
    let lower = lines[at].to_lowercase();
    (ENTER_HINTS.iter().any(|h| lower.contains(h)) && ESC_HINTS.iter().any(|h| lower.contains(h)))
        .then(|| Prompt {
            question: question_above(&lines[..at]),
            choices: Vec::new(),
            yes_no: false,
            keyed: false,
            write_in: None,
            notice: true,
        })
}

/// How to give `answer` to `prompt`: a choice number, `yes`/`no` (`y`/`n`), or text
/// matching one option. A `[y/n]` line takes `y`/`n` (anything else is typed as is);
/// with no prompt on screen, a reply is typed — but not an answer that only makes
/// sense as a pick (see [`looks_like_a_pick`]): typed into a menu mmux couldn't read,
/// its Enter would choose whatever the cursor is on. Errors name the choices.
pub fn plan(prompt: Option<&Prompt>, answer: &str) -> Result<Plan, String> {
    let answer = answer.trim();
    let word = answer.to_lowercase();
    let yes = matches!(word.as_str(), "yes" | "y");
    let no = matches!(word.as_str(), "no" | "n");
    // A notice has nothing to pick or type into: it continues on Enter, and that is
    // the only answering mmux automates — anything else would be a guess.
    if prompt.is_some_and(|p| p.notice) {
        return if yes
            || matches!(
                word.as_str(),
                "continue" | "enter" | "ok" | "okay" | "proceed"
            ) {
            Ok(Plan::Continue)
        } else {
            Err(format!(
                "the screen shows a notice that continues on Enter — answer “continue” to press \
it; to cancel it instead, send Escape yourself (`mmux keys <session> Escape`)"
            ))
        };
    }
    let Some(prompt) = prompt.filter(|p| p.yes_no || !p.choices.is_empty()) else {
        if looks_like_a_pick(answer) {
            return Err(format!(
                "no prompt detected on screen, and “{answer}” reads like a choice — typed \
blindly into a menu mmux can't read, its Enter would pick whatever the cursor is on. \
Check the screen, then pick with `mmux keys` (Up/Down, Enter), or pass --text to type it anyway"
            ));
        }
        return Ok(Plan::Type(answer.to_string()));
    };
    if prompt.yes_no {
        return Ok(Plan::Type(match (yes, no) {
            (true, _) => "y".into(),
            (_, true) => "n".into(),
            _ => answer.to_string(),
        }));
    }
    let choices = &prompt.choices;
    let pick = if let Ok(n) = word.parse::<u32>() {
        choices
            .iter()
            .position(|c| c.n == n)
            .ok_or_else(|| format!("there is no option {n}"))?
    } else if yes || no {
        let want = if yes { "yes" } else { "no" };
        choices
            .iter()
            .position(|c| starts_with_word(&c.label.to_lowercase(), want))
            .ok_or_else(|| format!("no option starts with “{want}”"))?
    } else {
        let hits: Vec<usize> = (0..choices.len())
            .filter(|&i| choices[i].label.to_lowercase().contains(&word))
            .collect();
        let leading: Vec<usize> = hits
            .iter()
            .copied()
            .filter(|&i| choices[i].label.to_lowercase().starts_with(&word))
            .collect();
        match (hits.as_slice(), leading.as_slice()) {
            ([i], _) | (_, [i]) if !word.is_empty() => *i,
            ([], _) if prompt.write_in.is_some() => {
                return Ok(Plan::WriteIn {
                    key: prompt.write_in.clone().unwrap_or_default(),
                    text: answer.to_string(),
                })
            }
            ([], _) => {
                return Err(format!(
                    "“{answer}” is none of the options — to type free text, use `mmux send`"
                ))
            }
            _ => return Err(format!("“{answer}” matches more than one option")),
        }
    };
    if prompt.keyed && choices[pick].n <= 9 {
        return Ok(Plan::Press(choices[pick].clone()));
    }
    let at = choices.iter().position(|c| c.selected).unwrap_or(0);
    Ok(Plan::Select {
        moves: pick as i32 - at as i32,
        choice: choices[pick].clone(),
    })
}

/// Whether `answer` reads as picking an option rather than replying: a bare number, or
/// one that opens with a menu word (`yes`, `No, exit`, `Allow`, `Yes, I trust this
/// folder`).
fn looks_like_a_pick(answer: &str) -> bool {
    const PICKS: &[&str] = &[
        "yes", "no", "y", "n", "ok", "okay", "allow", "deny", "accept", "decline", "reject",
        "approve", "cancel", "proceed", "continue", "always", "never", "skip", "exit", "quit",
        "trust", "don't", "dont",
    ];
    let lower = answer.trim().to_lowercase();
    lower.len() <= 2 && !lower.is_empty() && lower.chars().all(|c| c.is_ascii_digit())
        || PICKS.iter().any(|w| starts_with_word(&lower, w))
}

/// `label` begins with the whole word `word` (`No, and…` for `no`; not `None`).
fn starts_with_word(label: &str, word: &str) -> bool {
    label
        .strip_prefix(word)
        .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
}

/// The choices as one line, for an error or a report: `1. Yes · 2. No`.
pub fn list(choices: &[Choice]) -> String {
    choices
        .iter()
        .map(|c| format!("{}. {}", c.n, c.label))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    const CLAUDE: &str = "\
● I'll clean the build directory.

╭──────────────────────────────────────────────╮
│ Bash command                                 │
│                                              │
│   rm -rf build                               │
│   Remove the build output                    │
│                                              │
│ Do you want to proceed?                      │
│ ❯ 1. Yes                                     │
│   2. Yes, and don't ask again for rm in /x   │
│   3. No, and tell Claude what to do (esc)    │
╰──────────────────────────────────────────────╯
";

    const CODEX: &str = "\
  Would you like to run the following command?

  $ cargo test

› 1. Yes, proceed (y)
  2. Yes, and don't ask again for this command (a)
  3. No, and tell Codex what to do differently (esc)

  Press enter to confirm or esc to cancel
";

    const QUESTION: &str = "\
 ☐ Approach

 Which approach should we take?

   1. Rewrite it
      Start over with a cleaner design
 ❯ 2. Patch it
      Smallest change that fixes the bug
   3. Type something.
 ──────────────────────
   4. Chat about this

 Enter to select · ↑/↓ to navigate · Esc to cancel
";

    /// Claude Code's folder-trust dialog, as a `mmux new agent --prompt …` in a folder
    /// it had never seen showed it: options without numbers, the cursor on "No".
    const TRUST: &str = "\
────────────────────────────────────────────────────────────────────────────────
 Accessing workspace:

 /Users/mvr/Development/Private/mealmate

 Quick safety check: Is this a project you created or one you trust? (Like your own code, a
 well-known open source project, or work from your team). If not, take a moment to review what's in
 this folder first.

 Claude Code'll be able to read, edit, and execute files here.

 Security guide

 ❯ No, exit
   Yes, I trust this folder

 Enter to confirm · Esc to cancel









";

    /// Grok 1.0's permission dialog under its working footer, as `mmux read` showed it
    /// (the scrollbar column trimmed): the `●` follows the cursor.
    const GROK_PERMISSION: &str = "\
     ◆ Running remove file and fetch example.com                                     █
   ◆ Remove file and fetch example.com… 1.8s                      5.6s ⇣19.4k [↓][stop]
  ┃
  ┃  ›  Remove file and fetch example.com
  ┃  │ rm -rf made_by_shell.txt && curl -s https://example.com -o ex.html
  ┃  ← → narrow scope
  ┃
  ┃  1 (○) Yes, and don't ask again for anything (always-approve mode)
  ┃  2 (●) Yes, proceed
  ┃  3 (○) No, reject (type to add feedback)
  ┃  4 (○) Never allow: rm -rf
  ┃

  1/4:select  │  Tab:next option  │  ←/→:scope  │  Ctrl+o:always-approve  │  Ctrl+c:cancel
";

    /// Codex's start-up update dialog, which blocks its TUI until answered.
    const CODEX_UPDATE: &str = "\
  Update available · 0.178.0 → 0.180.0
  Release notes: https://github.com/openai/codex/releases/latest

› 1. Update now (runs `sh -c 's=$(curl -fsSL https://chatgpt.com/codex/install.sh) && eval \"$s\"'`)
  2. Skip
  3. Skip until next version

  enter continue · esc skip
";

    /// Grok 1.0.122's: a key is skipped, and the always-approve row has none.
    const GROK_PERMISSION_GAPPED: &str = "\
   ◆ Fetch example.com response headers… 1m0s                   1m2s ⇣20.3k [↓][stop]
  ┃
  ┃  ›  Fetch example.com response headers
  ┃  │ curl -sI https://example.com
  ┃  ←/→ widen/narrow scope · e edit pattern
  ┃
  ┃  1 (○) Always allow: curl -sI
  ┃  3 (●) Yes, proceed
  ┃  4 (○) No, reject (type to add feedback)
  ┃  5 (○) Never allow: curl -sI
  ┃    (○) Yes, and don't ask again for anything (always-approve mode)
  ┃

  1/5:select  │  Tab:next option  │  ←/→:scope  │  e:edit pattern  │  Ctrl+c:cancel
";

    /// Grok's question tool: nothing marked, the cursor a highlight, a free-text row.
    const GROK_QUESTION: &str = "\
   ◆ Waiting on answers for Which color do you prefer?            8.8s ⇣21.2k [stop]
  ┃
  ┃  Which color do you prefer?
  ┃
  ┃
  ┃  1 (○) Red (Recommended)  You prefer red.                                  █
  ┃  2 (○) Green              You prefer green.                                █
  ┃  3 (○) Blue               You prefer blue.                                 █
  ┃  z (○) Type your answer here
  ┃
  ┃  ↑/↓ navigate · y copy                                            Enter:submit
  ┃
  Tab:next answer  │  Esc:scrollback  │  Shift+x:dismiss
";

    /// Claude Code's auto-mode-classifier billing notice, as T-0076's live
    /// reproduction showed it (2026-11-03, v0.13.17): a modal with no options and no
    /// cursor, drawn over the input box mid-turn while a Bash call waited — and
    /// `mmux wait` read the blocked agent as idle-done because nothing on this screen
    /// was recognized.
    const NOTICE: &str = "\
● Bash(git remote -v && git log --oneline -3)
  ⎿  Waiting…

────────────────────────────────────────────────────────────────────────────────
  We're changing auto mode to no longer charge for classifier requests in Claude
  Code.

  However, this session isn't eligible because your requests go through
  www.cs.technik.fhnw.ch, which isn't compatible with this update.

  Nothing breaks: auto mode keeps working, and its classifier requests are billed as
  before.

  To fix it and access the new version of auto mode, ask your gateway to implement:
  https://code.claude.com/docs/en/auto-mode-classifier-billing

  Enter to continue · Esc to cancel
";

    #[test]
    fn reads_claude_s_optionless_notice_dialog() {
        let p = parse(&screen(NOTICE))
            .unwrap_or_else(|| panic!("the blocking notice must be detected as needing input"));
        assert!(p.notice && p.choices.is_empty());
        // Continuing is the one answer a notice takes; cancelling is mmux's no.
        assert_eq!(plan(Some(&p), "continue"), Ok(Plan::Continue));
        assert_eq!(plan(Some(&p), "Enter"), Ok(Plan::Continue));
        assert_eq!(plan(Some(&p), "yes"), Ok(Plan::Continue));
        assert!(plan(Some(&p), "no").is_err());
        assert!(plan(Some(&p), "explain").is_err());
        // Borders and blank rows may sit below the hint line.
        let bordered = format!("{NOTICE}╰────────────────────────────────────────────╯\n\n\n");
        assert!(parse(&screen(&bordered)).unwrap().notice);
    }

    #[test]
    fn an_echoed_or_footered_hint_pair_is_not_a_notice() {
        // Echoed while idle: the agent's own input box and footer sit below the echo,
        // so the pair is not the screen's last word.
        let echoed = "\
See the dialog (Enter to continue · Esc to cancel) for details.
────────────────────
❯
────────────────────
  ⏵⏵ auto mode on (shift+tab to cycle)
";
        assert_eq!(parse(&screen(echoed)), None);
        // Echoed while working: the working footer is below it.
        let working = "\
The dialog asks: Enter to continue · Esc to cancel
⠋ Thinking… [stop]
";
        assert_eq!(parse(&screen(working)), None);
        // One family alone is no notice.
        assert_eq!(parse(&screen("Done.\nPress enter to continue\n")), None);
        assert_eq!(parse(&screen("Done.\nEsc to cancel any time\n")), None);
        // A confirm hint implies an option the cursor sits on: never blind-Entered as
        // a notice, even optionless (the menu shapes own those screens).
        assert_eq!(
            parse(&screen(
                "Codex wants to run:\n$ cargo test\n\nPress enter to confirm or esc to cancel\n"
            )),
            None
        );
        // A finished Grok agent quoting the pair in its last words: its mode line sits
        // below the echo, so the pair is not the screen's last word.
        let grok_done = "\
     ◆ Ask Which color do you prefer?
     The dialog says Enter to continue · Esc to cancel.
  ╭──────────────────╮
  │ ❯                │
  ╰── Grok 4.7 ──────╯
  Shift+Tab:mode  │  Ctrl+x:shortcuts
";
        assert_eq!(parse(&screen(grok_done)), None);
    }

    #[test]
    fn reads_codex_s_update_dialog() {
        let p = parse(&screen(CODEX_UPDATE)).unwrap();
        assert_eq!(
            p.choices
                .iter()
                .map(|c| c.label.as_str())
                .collect::<Vec<_>>()[1..],
            ["Skip", "Skip until next version"]
        );
        assert!(p.choices[0].selected && p.choices[0].label.starts_with("Update now"));
    }

    #[test]
    fn reads_and_answers_grok_s_radio_menus() {
        let g = parse(&screen(GROK_PERMISSION_GAPPED)).unwrap();
        assert_eq!(
            g.choices.iter().map(|c| c.n).collect::<Vec<_>>(),
            [1, 3, 4, 5]
        );
        assert_eq!(
            g.question.as_deref(),
            Some("Fetch example.com response headers: curl -sI https://example.com")
        );
        // Its own key picks a row, whatever its place in the list.
        assert!(matches!(plan(Some(&g), "yes"), Ok(Plan::Press(c)) if c.n == 3));
        assert!(matches!(plan(Some(&g), "no"), Ok(Plan::Press(c)) if c.n == 4));
        assert!(plan(Some(&g), "2").is_err());
        let p = parse(&screen(GROK_PERMISSION)).unwrap();
        assert!(p.keyed);
        assert_eq!(
            p.question.as_deref(),
            Some("Remove file and fetch example.com: rm -rf made_by_shell.txt && curl -s https://example.com -o ex.html")
        );
        assert_eq!(
            list(&p.choices),
            "1. Yes, and don't ask again for anything (always-approve mode) · 2. Yes, proceed · \
3. No, reject (type to add feedback) · 4. Never allow: rm -rf"
        );
        assert!(p.choices[1].selected);
        // Its key picks an option outright, wherever the cursor is.
        for (answer, n) in [("2", 2), ("no", 3), ("never", 4), ("yes, proceed", 2)] {
            match plan(Some(&p), answer) {
                Ok(Plan::Press(c)) => assert_eq!(c.n, n, "{answer}"),
                other => panic!("{answer}: {other:?}"),
            }
        }

        let q = parse(&screen(GROK_QUESTION)).unwrap();
        assert_eq!(q.question.as_deref(), Some("Which color do you prefer?"));
        assert_eq!(
            list(&q.choices),
            "1. Red (Recommended) · 2. Green · 3. Blue"
        );
        assert!(q.choices.iter().all(|c| !c.selected));
        assert!(matches!(plan(Some(&q), "blue"), Ok(Plan::Press(c)) if c.n == 3));
        // An answer none of its options give goes in through the free-text row; the
        // permission dialog has none, so there it is refused.
        assert_eq!(q.write_in.as_deref(), Some("z"));
        assert_eq!(
            plan(Some(&q), "Zurich"),
            Ok(Plan::WriteIn {
                key: "z".into(),
                text: "Zurich".into()
            })
        );
        assert!(plan(Some(&p), "Zurich").is_err());

        // Once answered, the dialog is gone and the transcript's echo of it is no menu.
        let done = "\
     ◆ Ask Which color do you prefer?
     You prefer blue.
  ╭──────────────────╮
  │ ❯                │
  ╰── Grok 4.7 ──────╯
  Shift+Tab:mode  │  Ctrl+x:shortcuts
";
        assert_eq!(parse(&screen(done)), None);
        // Radio-looking lines with no selection hint below are output, not a menu.
        assert_eq!(parse(&screen("1 (○) one\n2 (●) two\nDone.\n")), None);
    }

    #[test]
    fn reads_claude_s_unnumbered_trust_dialog() {
        let mut rows = screen(TRUST);
        let p = parse(&rows).unwrap();
        assert_eq!(
            p.question.as_deref(),
            Some("Quick safety check: Is this a project you created or one you trust?")
        );
        assert_eq!(
            list(&p.choices),
            "1. No, exit · 2. Yes, I trust this folder"
        );
        assert!(p.choices[0].selected && !p.choices[1].selected);
        // The same dialog with its blank lines squeezed out, as pasted from a screen.
        rows.retain(|l| !l.trim().is_empty());
        assert_eq!(parse(&rows).unwrap().choices, p.choices);

        for answer in ["Yes, I trust this folder", "2", "yes", "trust"] {
            assert!(
                matches!(plan(Some(&p), answer), Ok(Plan::Select { moves: 1, .. })),
                "{answer}"
            );
        }
        assert!(matches!(
            plan(Some(&p), "No"),
            Ok(Plan::Select { moves: 0, .. })
        ));
        // Once trusted, the cursor sits on "Yes".
        let moved = TRUST
            .replace(" ❯ No, exit", "   No, exit")
            .replace("   Yes, I trust", " ❯ Yes, I trust");
        let p = parse(&screen(&moved)).unwrap();
        assert!(p.choices[1].selected);
        assert!(matches!(
            plan(Some(&p), "1"),
            Ok(Plan::Select { moves: -1, .. })
        ));
    }

    #[test]
    fn an_echoed_message_is_not_an_unnumbered_menu() {
        // A multi-line message shown after Claude's `❯`, with its idle footer below.
        let echoed = "\
❯ fix the parser
  then update the docs
⏺ Done.

────────────────────
❯
────────────────────
  ⏵⏵ auto mode on (shift+tab to cycle)
";
        assert_eq!(parse(&screen(echoed)), None);
        // …and the same with a hint too far below to belong to it.
        let far = "\
❯ fix the parser
  then update the docs
⏺ Done.
one
two
Press enter to continue
";
        assert_eq!(parse(&screen(far)), None);
        // A lone cursor line is no menu either.
        assert_eq!(parse(&screen("❯ Yes\n\nEnter to confirm\n")), None);
    }

    #[test]
    fn reads_claude_codex_and_question_menus() {
        let p = parse(&screen(CLAUDE)).unwrap();
        assert_eq!(p.question.as_deref(), Some("Do you want to proceed?"));
        assert_eq!(p.choices.len(), 3);
        assert!(p.choices[0].selected);
        assert_eq!(p.choices[1].label, "Yes, and don't ask again for rm in /x");

        let p = parse(&screen(CODEX)).unwrap();
        assert_eq!(
            p.question.as_deref(),
            Some("Would you like to run the following command?")
        );
        assert_eq!(p.choices.len(), 3);

        let p = parse(&screen(QUESTION)).unwrap();
        assert_eq!(
            p.question.as_deref(),
            Some("Which approach should we take?")
        );
        assert_eq!(
            p.choices.iter().map(|c| c.n).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert!(p.choices[1].selected);
    }

    #[test]
    fn a_numbered_list_is_not_a_menu() {
        // An echoed numbered prompt while the agent works: cursor-like glyph, but no
        // selection hint (`esc to interrupt` doesn't count).
        let echoed = "\
> 1. fix the tests
  2. update the docs

✻ Working… (esc to interrupt)
";
        assert_eq!(parse(&screen(echoed)), None);
        // An answer in a numbered list: no cursor at all.
        let answer = "\
Done. I changed:
1. the parser
2. the docs
Press Enter to continue
";
        assert_eq!(parse(&screen(answer)), None);
        // A menu that has scrolled far above the bottom is history, not a prompt.
        let old = format!("{CLAUDE}{}", "output line\n".repeat(NEAR_BOTTOM));
        assert_eq!(parse(&screen(&old)), None);
        // Numbering must start at 1.
        let partial = "❯ 2. Yes\n  3. No (esc)\n";
        assert_eq!(parse(&screen(partial)), None);
    }

    #[test]
    fn reads_a_yes_no_line() {
        let p = parse(&screen("Overwrite config.toml? [y/N] ")).unwrap();
        assert!(p.yes_no);
        assert_eq!(p.question.as_deref(), Some("Overwrite config.toml? [y/N]"));
        assert_eq!(parse(&screen("$ ls\nsrc  docs\n$ ")), None);
    }

    #[test]
    fn plans_numbers_yes_no_and_label_text() {
        let claude = parse(&screen(CLAUDE)).unwrap();
        let moves = |a: &str| match plan(Some(&claude), a) {
            Ok(Plan::Select { moves, .. }) => moves,
            other => panic!("{a}: {other:?}"),
        };
        assert_eq!(moves("1"), 0);
        assert_eq!(moves("3"), 2);
        assert_eq!(moves("yes"), 0);
        assert_eq!(moves("No"), 2);
        assert_eq!(moves("don't ask"), 1);
        assert!(plan(Some(&claude), "7").is_err());
        assert!(plan(Some(&claude), "maybe later").is_err());
        // Two options contain "yes": ambiguous unless only one starts with it.
        assert!(plan(Some(&claude), "and").is_err());

        // From a cursor further down, moving up is negative.
        let q = parse(&screen(QUESTION)).unwrap();
        assert!(matches!(
            plan(Some(&q), "1"),
            Ok(Plan::Select { moves: -1, .. })
        ));
        assert!(matches!(
            plan(Some(&q), "chat"),
            Ok(Plan::Select { moves: 2, .. })
        ));

        let yn = parse(&screen("Continue? (y/n)")).unwrap();
        assert_eq!(plan(Some(&yn), "yes"), Ok(Plan::Type("y".into())));
        assert_eq!(plan(Some(&yn), "N"), Ok(Plan::Type("n".into())));

        // Nothing on screen to pick from: the answer is typed as a reply — unless it
        // only makes sense as a pick, which typed into an unread menu picks blindly.
        assert_eq!(plan(None, " use A "), Ok(Plan::Type("use A".into())));
        assert_eq!(
            plan(None, "nothing yet"),
            Ok(Plan::Type("nothing yet".into()))
        );
        for pick in [
            "2",
            "yes",
            "N",
            "Yes, I trust this folder",
            "No, exit",
            "allow",
        ] {
            assert!(plan(None, pick).is_err(), "{pick}");
        }
    }
}
