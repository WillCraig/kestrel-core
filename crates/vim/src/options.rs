//! Vim `:set` options for the IdeaVim config layer (issue #96).
//!
//! [`VimOptions`] is the single mutable options record the config loader
//! writes and the replay engine reads. It deliberately covers exactly
//! the option vocabulary Will's `.ideavimrc` uses (plus the usual Vim
//! abbreviations and a few neighbours such as `shiftwidth`/`wrapscan`
//! the engine already honours); anything else is an `E518` error the
//! loader reports as a warning with its line number instead of
//! aborting. IDEA-only options (`ideaput`, …) are accepted and
//! ignored, matching the issue checklist; `ideajoin` is honoured
//! by `J` (#527).

use crate::search::SearchOptions;
use kestrel_editor::FOLD_LEVEL_ALL_OPEN;

/// Editor options settable from `:set` lines (see module docs).
#[derive(Debug, Clone, PartialEq)]
pub struct VimOptions {
    /// `number` — absolute line number on the cursor line.
    pub number: bool,
    /// `relativenumber` — relative numbers beside the cursor line.
    pub relativenumber: bool,
    /// `wrap` (off with `nowrap`) — soft-wrap long lines.
    pub wrap: bool,
    /// `scrolloff` — lines of context kept around the cursor.
    pub scrolloff: usize,
    /// `sidescrolloff` — columns of context kept around the cursor.
    pub sidescrolloff: usize,
    /// `incsearch` — preview matches while typing a pattern.
    pub incsearch: bool,
    /// `hlsearch` — highlight matches.
    pub hlsearch: bool,
    /// `ignorecase` — case-insensitive search.
    pub ignorecase: bool,
    /// `smartcase` — lowercase patterns ignore case (with `ignorecase`).
    pub smartcase: bool,
    /// `wrapscan` — wrap searches around the buffer ends.
    pub wrapscan: bool,
    /// `showmode` — show the current mode in the status bar.
    pub showmode: bool,
    /// `showcmd` — show the pending operator/count in the status bar.
    pub showcmd: bool,
    /// `timeout` — pending mappings expire after `timeoutlen`.
    pub timeout: bool,
    /// `timeoutlen` — mapping timeout in milliseconds.
    pub timeoutlen: u64,
    /// `clipboard=unnamedplus` — the unnamed register mirrors the
    /// system clipboard.
    pub unnamedplus: bool,
    /// `clipboard=ideaput` — accepted, IDEA-only, has no effect here.
    pub ideaput: bool,
    /// `ideajoin` — IDEA-style join lines: `J` strips trailing
    /// blanks from the accumulated text before joining (#527).
    pub ideajoin: bool,
    /// `idearefactormode` — accepted, IDEA-only, stored verbatim.
    pub idearefactormode: String,
    /// `commentary` — bundled comment plugin (`gcc`/`gc{motion}`/
    /// visual `gc`); gates dispatch, off by default (#351).
    pub commentary: bool,
    /// `surround` — bundled surround plugin (`ys`/`cs`/`ds`/`S` and
    /// the `gsa`/`gsd`/`gsr` aliases); gates dispatch, off by
    /// default (#351).
    pub surround: bool,
    /// `mini-ai` — any-quote/any-bracket text objects (`iq`/`ib`…);
    /// gates dispatch, off by default (#351). Off: `iq`/`aq` do not
    /// exist and `ib`/`ab` are the classic paren-only objects.
    pub mini_ai: bool,
    /// `argtextobj` — argument text object (`ia`/`aa`); gates
    /// dispatch, off by default (#462). Off: `ia`/`aa` do not
    /// exist, like the other bundled IdeaVim plugins.
    pub argtextobj: bool,
    /// `NERDTree` — accepted; the file explorer is Kestrel's own.
    pub nerdtree: bool,
    /// `sneak` — two-character jump (`s{aa}`/`S{aa}`); engine in
    /// `VimState::set_sneak` (#209), synced from this option.
    pub sneak: bool,
    /// `easymotion` — easymotion plugin surface (issue #460): the
    /// `<Plug>(easymotion-…)` entry points resolve through the
    /// sneak/find machinery. Accepted and stored; does not rebind
    /// `s`/`S` (that stays `set sneak`'s job).
    pub easymotion: bool,
    /// `which-key` — enable the pending-key hint popup model.
    pub which_key: bool,
    /// `highlightedyank` — flash the yanked text (#459): yanks emit
    /// a `YankHighlight` effect for the shell to paint briefly.
    pub highlightedyank: bool,
    /// `shiftwidth` — indent step for `>`/`<`.
    pub shiftwidth: usize,
    /// Whether `shiftwidth` was set explicitly (`set shiftwidth=…`
    /// in a config or at runtime), as opposed to carrying the
    /// default. The engine lets an explicit width win over the
    /// per-language indent width derived from the file name.
    pub shiftwidth_explicit: bool,
    /// `tabstop` — stored for the shell; the text engine uses chars.
    pub tabstop: usize,
    /// `foldenable` — whether installed folds hide lines (#741).
    pub foldenable: bool,
    /// `foldlevel` — folds with `level > foldlevel` are closed (#741);
    /// clamped to `0..=99`, default 99 (everything open on open).
    pub foldlevel: i32,
}

impl Default for VimOptions {
    fn default() -> Self {
        Self {
            number: false,
            relativenumber: false,
            wrap: true,
            scrolloff: 0,
            sidescrolloff: 0,
            incsearch: false,
            hlsearch: false,
            ignorecase: false,
            smartcase: false,
            wrapscan: true,
            showmode: true,
            showcmd: true,
            timeout: true,
            timeoutlen: 1000,
            unnamedplus: false,
            ideaput: false,
            ideajoin: false,
            idearefactormode: String::new(),
            commentary: false,
            surround: false,
            mini_ai: false,
            argtextobj: false,
            nerdtree: false,
            sneak: false,
            easymotion: false,
            which_key: false,
            highlightedyank: false,
            shiftwidth: 8,
            shiftwidth_explicit: false,
            tabstop: 8,
            foldenable: true,
            foldlevel: FOLD_LEVEL_ALL_OPEN,
        }
    }
}

/// Boolean option names mapped to their current value (for `noopt`
/// resolution and `exists('&opt')`).
fn bool_option(options: &VimOptions, name: &str) -> Option<bool> {
    Some(match canonical(name) {
        "number" => options.number,
        "relativenumber" => options.relativenumber,
        "wrap" => options.wrap,
        "incsearch" => options.incsearch,
        "hlsearch" => options.hlsearch,
        "ignorecase" => options.ignorecase,
        "smartcase" => options.smartcase,
        "wrapscan" => options.wrapscan,
        "showmode" => options.showmode,
        "showcmd" => options.showcmd,
        "timeout" => options.timeout,
        "unnamedplus" => options.unnamedplus,
        "ideaput" => options.ideaput,
        "ideajoin" => options.ideajoin,
        "commentary" => options.commentary,
        "surround" => options.surround,
        "mini-ai" => options.mini_ai,
        "argtextobj" => options.argtextobj,
        "nerdtree" => options.nerdtree,
        "sneak" => options.sneak,
        "easymotion" => options.easymotion,
        "which-key" => options.which_key,
        "highlightedyank" => options.highlightedyank,
        "foldenable" => options.foldenable,
        _ => return None,
    })
}

/// Canonical spelling for common Vim abbreviations.
pub fn canonical(name: &str) -> &str {
    match name {
        "nu" => "number",
        "rnu" => "relativenumber",
        "so" => "scrolloff",
        "siso" => "sidescrolloff",
        "is" => "incsearch",
        "hls" => "hlsearch",
        "ic" => "ignorecase",
        "scs" => "smartcase",
        "ws" => "wrapscan",
        "smd" => "showmode",
        "sc" => "showcmd",
        "to" => "timeout",
        "ttm" => "timeoutlen",
        "sw" => "shiftwidth",
        "ts" => "tabstop",
        "fen" => "foldenable",
        "fdl" => "foldlevel",
        "nrformats" | "complete" => "",
        "NERDTree" => "nerdtree",
        other => other,
    }
}

/// Whether `name` is a boolean option (after canonicalisation).
pub fn is_bool_option(name: &str) -> bool {
    bool_option(&VimOptions::default(), name).is_some()
}

/// Whether `name` is any option this layer knows.
pub fn is_known_option(name: &str) -> bool {
    is_bool_option(name)
        || matches!(
            canonical(name),
            "scrolloff"
                | "sidescrolloff"
                | "timeoutlen"
                | "clipboard"
                | "idearefactormode"
                | "shiftwidth"
                | "tabstop"
                | "foldlevel"
        )
}

impl VimOptions {
    /// The search behaviour these options imply.
    pub fn search_options(&self) -> SearchOptions {
        SearchOptions {
            ignorecase: self.ignorecase,
            smartcase: self.smartcase,
            wrapscan: self.wrapscan,
            hlsearch: self.hlsearch,
            incsearch: self.incsearch,
        }
    }

    /// Current boolean value of an option, if it is boolean.
    pub fn bool_value(&self, name: &str) -> Option<bool> {
        bool_option(self, name)
    }

    /// The `clipboard` value as `:set clipboard?` prints it: the
    /// active flags joined with commas (empty when none are set).
    fn clipboard_value(&self) -> String {
        let mut flags = Vec::new();
        if self.unnamedplus {
            flags.push("unnamedplus");
        }
        if self.ideaput {
            flags.push("ideaput");
        }
        flags.join(",")
    }

    /// Describes one option the way `:set opt?` prints it: a boolean
    /// as its bare name (`number`) or `no`-prefixed name
    /// (`nonumber`) by current value, any other option as
    /// `name=value` with the canonical (long) name.
    fn describe(&self, canon: &str) -> Option<String> {
        if let Some(on) = self.bool_value(canon) {
            return Some(if on {
                canon.to_string()
            } else {
                format!("no{canon}")
            });
        }
        Some(match canon {
            "scrolloff" => format!("scrolloff={}", self.scrolloff),
            "sidescrolloff" => format!("sidescrolloff={}", self.sidescrolloff),
            "timeoutlen" => format!("timeoutlen={}", self.timeoutlen),
            "shiftwidth" => format!("shiftwidth={}", self.shiftwidth),
            "tabstop" => format!("tabstop={}", self.tabstop),
            "clipboard" => format!("clipboard={}", self.clipboard_value()),
            "idearefactormode" => format!("idearefactormode={}", self.idearefactormode),
            "foldlevel" => format!("foldlevel={}", self.foldlevel),
            _ => return None,
        })
    }

    /// Answers a `:set opt?` query token: the option's current
    /// `:set` line (see [`Self::describe`]), or an `E518` message
    /// when the name is not a known option. A trailing `?` is
    /// stripped when present; the `noopt?` spelling queries the
    /// same boolean option.
    ///
    /// # Errors
    ///
    /// Returns an `E518`-style message for unknown options.
    pub fn query_token(&self, token: &str) -> Result<String, String> {
        let name = token
            .trim()
            .strip_suffix('?')
            .unwrap_or_else(|| token.trim());
        if let Some(rest) = name.strip_prefix("no") {
            if let Some(line) = self.describe(canonical(rest)) {
                return Ok(line);
            }
        }
        self.describe(canonical(name))
            .ok_or_else(|| format!("E518: Unknown option: {name}"))
    }

    /// One `:set` line per known option, sorted by canonical name —
    /// the listing bare `:set` prints. Booleans use their `no`-form
    /// when off; `unnamedplus`/`ideaput` appear only inside the
    /// `clipboard=` line, as in Vim.
    pub fn list_lines(&self) -> Vec<String> {
        const BOOLS: [&str; 21] = [
            "number",
            "relativenumber",
            "wrap",
            "incsearch",
            "hlsearch",
            "ignorecase",
            "smartcase",
            "wrapscan",
            "showmode",
            "showcmd",
            "timeout",
            "ideajoin",
            "commentary",
            "surround",
            "mini-ai",
            "argtextobj",
            "nerdtree",
            "sneak",
            "which-key",
            "highlightedyank",
            "foldenable",
        ];
        const VALUES: [&str; 8] = [
            "scrolloff",
            "sidescrolloff",
            "timeoutlen",
            "shiftwidth",
            "tabstop",
            "clipboard",
            "idearefactormode",
            "foldlevel",
        ];
        let mut lines: Vec<(&str, String)> = BOOLS
            .iter()
            .chain(VALUES.iter())
            .filter_map(|&canon| self.describe(canon).map(|line| (canon, line)))
            .collect();
        lines.sort_by_key(|(canon, _)| *canon);
        lines.into_iter().map(|(_, line)| line).collect()
    }

    /// [`Self::list_lines`] joined into one message body, as bare
    /// `:set` emits it.
    pub fn describe_all(&self) -> String {
        self.list_lines().join("\n")
    }

    /// Applies one `:set` token (`opt`, `noopt`, `opt!`, `opt=value`,
    /// `opt+=value`, `opt-=value`).
    ///
    /// # Errors
    ///
    /// Returns an `E518`-style message for unknown options and a plain
    /// message for type errors (a value-less numeric option, toggling a
    /// non-boolean). The caller reports it and keeps going.
    pub fn apply_token(&mut self, token: &str) -> Result<(), String> {
        let token = token.trim();
        if token.is_empty() {
            return Ok(());
        }
        // Toggle form: `opt!`.
        if let Some(name) = token.strip_suffix('!') {
            let canon = canonical(name);
            let Some(current) = self.bool_value(canon) else {
                return Err(format!("E518: Unknown option: {name}"));
            };
            return self.set_bool(canon, !current);
        }
        // Assignment forms.
        for op in ["+=", "-=", "="] {
            if let Some((name, value)) = token.split_once(op) {
                return self.apply_assignment(name.trim(), op, value.trim());
            }
        }
        // `noopt` form.
        if let Some(rest) = token.strip_prefix("no") {
            if self.bool_value(rest).is_some() {
                let canon = canonical(rest).to_string();
                return self.set_bool(&canon, false);
            }
        }
        // Plain boolean enable.
        let canon = canonical(token);
        if self.bool_value(canon).is_some() {
            let canon = canon.to_string();
            return self.set_bool(&canon, true);
        }
        if is_known_option(token) {
            return Err(format!("Option requires a value: {token}"));
        }
        Err(format!("E518: Unknown option: {token}"))
    }

    fn apply_assignment(&mut self, name: &str, op: &str, value: &str) -> Result<(), String> {
        let canon = canonical(name);
        let num = |v: &str| -> Result<usize, String> {
            v.parse::<usize>()
                .map_err(|_| format!("Invalid number for option {name}: {v:?}"))
        };
        match canon {
            "scrolloff" => self.scrolloff = num(value)?,
            "sidescrolloff" => self.sidescrolloff = num(value)?,
            "timeoutlen" => {
                self.timeoutlen = value
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid number for option {name}: {value:?}"))?
            }
            "shiftwidth" => {
                self.shiftwidth = num(value)?.max(1);
                self.shiftwidth_explicit = true;
            }
            "tabstop" => self.tabstop = num(value)?.max(1),
            "foldlevel" => {
                self.foldlevel = value
                    .parse::<i32>()
                    .map_err(|_| format!("Invalid number for option {name}: {value:?}"))?
                    .clamp(0, FOLD_LEVEL_ALL_OPEN);
            }
            "clipboard" => self.apply_clipboard(op, value),
            "idearefactormode" => self.idearefactormode = value.to_string(),
            _ if self.bool_value(canon).is_some() => {
                return Err(format!("Boolean option requires no value: {name}"));
            }
            _ => return Err(format!("E518: Unknown option: {name}")),
        }
        Ok(())
    }

    fn apply_clipboard(&mut self, op: &str, value: &str) {
        let apply_one = |options: &mut VimOptions, item: &str| match item {
            "unnamedplus" => options.unnamedplus = op != "-=",
            "ideaput" => options.ideaput = op != "-=",
            _ => {}
        };
        if op == "=" {
            self.unnamedplus = false;
            self.ideaput = false;
        }
        for item in value.split(',') {
            let item = item.trim();
            if !item.is_empty() {
                apply_one(self, item);
            }
        }
    }

    fn set_bool(&mut self, canon: &str, on: bool) -> Result<(), String> {
        match canon {
            "number" => self.number = on,
            "relativenumber" => self.relativenumber = on,
            "wrap" => self.wrap = on,
            "incsearch" => self.incsearch = on,
            "hlsearch" => self.hlsearch = on,
            "ignorecase" => self.ignorecase = on,
            "smartcase" => self.smartcase = on,
            "wrapscan" => self.wrapscan = on,
            "showmode" => self.showmode = on,
            "showcmd" => self.showcmd = on,
            "timeout" => self.timeout = on,
            "unnamedplus" => self.unnamedplus = on,
            "ideaput" => self.ideaput = on,
            "ideajoin" => self.ideajoin = on,
            "commentary" => self.commentary = on,
            "surround" => self.surround = on,
            "mini-ai" => self.mini_ai = on,
            "argtextobj" => self.argtextobj = on,
            "nerdtree" => self.nerdtree = on,
            "sneak" => self.sneak = on,
            "easymotion" => self.easymotion = on,
            "which-key" => self.which_key = on,
            "highlightedyank" => self.highlightedyank = on,
            "foldenable" => self.foldenable = on,
            other => return Err(format!("E518: Unknown option: {other}")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_forms() {
        let mut o = VimOptions::default();
        o.apply_token("number").unwrap();
        assert!(o.number);
        o.apply_token("nonumber").unwrap();
        assert!(!o.number);
        o.apply_token("number!").unwrap();
        assert!(o.number);
        o.apply_token("nowrap").unwrap();
        assert!(!o.wrap);
        o.apply_token("wrap!").unwrap();
        assert!(o.wrap);
        o.apply_token("scrolloff=4").unwrap();
        assert_eq!(o.scrolloff, 4);
        o.apply_token("rnu").unwrap();
        assert!(o.relativenumber);
        o.apply_token("timeoutlen=500").unwrap();
        assert_eq!(o.timeoutlen, 500);
    }

    #[test]
    fn clipboard_and_ignored_idea_options() {
        let mut o = VimOptions::default();
        o.apply_token("clipboard=unnamedplus,ideaput").unwrap();
        assert!(o.unnamedplus && o.ideaput);
        o.apply_token("clipboard-=unnamedplus").unwrap();
        assert!(!o.unnamedplus && o.ideaput);
        o.apply_token("ideajoin").unwrap();
        o.apply_token("idearefactormode=select").unwrap();
        assert!(o.ideajoin);
        assert_eq!(o.idearefactormode, "select");
    }

    #[test]
    fn plugin_and_which_key_toggles() {
        let mut o = VimOptions::default();
        for token in [
            "commentary",
            "surround",
            "mini-ai",
            "argtextobj",
            "NERDTree",
        ] {
            o.apply_token(token).unwrap();
        }
        assert!(o.commentary && o.surround && o.mini_ai && o.argtextobj);
        o.apply_token("which-key").unwrap();
        assert!(o.which_key);
        o.apply_token("nowhich-key").unwrap();
        assert!(!o.which_key);
        // Option names are case-sensitive in the file (`NERDTree`), but
        // the canonical lookup is exact; `nerdtree` also works.
        o.apply_token("nerdtree").unwrap();
        assert!(o.nerdtree);
    }

    #[test]
    fn highlightedyank_toggle_forms() {
        let mut o = VimOptions::default();
        assert!(!o.highlightedyank);
        o.apply_token("highlightedyank").unwrap();
        assert!(o.highlightedyank);
        assert_eq!(
            o.query_token("highlightedyank?").unwrap(),
            "highlightedyank"
        );
        o.apply_token("highlightedyank!").unwrap();
        assert!(!o.highlightedyank);
        o.apply_token("highlightedyank!").unwrap();
        assert!(o.highlightedyank);
        o.apply_token("nohighlightedyank").unwrap();
        assert!(!o.highlightedyank);
    }

    #[test]
    fn unknown_and_bad_values_error() {
        let mut o = VimOptions::default();
        assert!(o.apply_token("frobnicate").unwrap_err().contains("E518"));
        assert!(o.apply_token("scrolloff").is_err());
        assert!(o.apply_token("scrolloff=wide").is_err());
        assert!(o.apply_token("number=true").is_err());
    }

    #[test]
    fn query_token_reports_current_values() {
        let mut o = VimOptions::default();
        // Booleans print the bare or `no`-prefixed canonical name.
        assert_eq!(o.query_token("number?").unwrap(), "nonumber");
        assert_eq!(o.query_token("nu?").unwrap(), "nonumber");
        assert_eq!(o.query_token("nonumber?").unwrap(), "nonumber");
        o.apply_token("number").unwrap();
        assert_eq!(o.query_token("number?").unwrap(), "number");
        assert!(o.number, "querying changes nothing");
        // Value options print `name=value`.
        assert_eq!(o.query_token("scrolloff?").unwrap(), "scrolloff=0");
        o.apply_token("scrolloff=4").unwrap();
        assert_eq!(o.query_token("so?").unwrap(), "scrolloff=4");
        assert_eq!(o.query_token("clipboard?").unwrap(), "clipboard=");
        o.apply_token("clipboard=unnamedplus,ideaput").unwrap();
        assert_eq!(
            o.query_token("clipboard?").unwrap(),
            "clipboard=unnamedplus,ideaput"
        );
        assert_eq!(
            o.query_token("idearefactormode?").unwrap(),
            "idearefactormode="
        );
        // Unknown options error without the `?`.
        let err = o.query_token("frobnicate?").unwrap_err();
        assert_eq!(err, "E518: Unknown option: frobnicate");
    }

    #[test]
    fn describe_all_lists_every_option_sorted() {
        let mut o = VimOptions::default();
        o.apply_token("number").unwrap();
        o.apply_token("scrolloff=3").unwrap();
        let all = o.describe_all();
        let lines: Vec<&str> = all.lines().collect();
        assert_eq!(lines.len(), 29, "one line per known option: {lines:?}");
        assert!(lines.contains(&"nohighlightedyank"));
        assert!(lines.contains(&"number"));
        assert!(lines.contains(&"wrap"));
        assert!(lines.contains(&"scrolloff=3"));
        assert!(lines.contains(&"clipboard="));
        // Canonical-name order: `argtextobj` sorts first and is off
        // by default.
        assert_eq!(lines[0], "noargtextobj");
    }

    #[test]
    fn search_options_follow_flags() {
        let mut o = VimOptions::default();
        o.apply_token("ignorecase").unwrap();
        o.apply_token("smartcase").unwrap();
        o.apply_token("hlsearch").unwrap();
        o.apply_token("incsearch").unwrap();
        let s = o.search_options();
        assert!(s.ignorecase && s.smartcase && s.hlsearch && s.incsearch && s.wrapscan);
    }

    #[test]
    fn fold_options_parse_query_describe_and_clamp() {
        let mut o = VimOptions::default();
        assert!(o.foldenable);
        assert_eq!(o.foldlevel, 99, "everything open by default");
        assert_eq!(o.query_token("foldenable?").unwrap(), "foldenable");
        assert_eq!(o.query_token("fen?").unwrap(), "foldenable");
        assert_eq!(o.query_token("foldlevel?").unwrap(), "foldlevel=99");
        assert_eq!(o.query_token("fdl?").unwrap(), "foldlevel=99");
        assert!(is_known_option("foldenable"));
        assert!(is_known_option("fdl"));

        o.apply_token("nofoldenable").unwrap();
        assert!(!o.foldenable);
        assert_eq!(o.query_token("foldenable?").unwrap(), "nofoldenable");
        o.apply_token("foldenable!").unwrap();
        assert!(o.foldenable);
        o.apply_token("fen").unwrap();
        assert!(o.foldenable);

        o.apply_token("foldlevel=0").unwrap();
        assert_eq!(o.foldlevel, 0);
        assert_eq!(o.query_token("foldlevel?").unwrap(), "foldlevel=0");
        o.apply_token("fdl=12").unwrap();
        assert_eq!(o.foldlevel, 12);
        o.apply_token("foldlevel=200").unwrap();
        assert_eq!(o.foldlevel, 99, "clamped to the open-all ceiling");
        o.apply_token("foldlevel=-3").unwrap();
        assert_eq!(o.foldlevel, 0, "clamped to zero");

        // Bad values and unknown options keep their errors.
        assert!(o
            .apply_token("foldlevel=loud")
            .unwrap_err()
            .contains("Invalid number"));
        assert!(o.apply_token("foldenable=true").is_err());
        assert!(o.apply_token("frobnicate").unwrap_err().contains("E518"));

        let all = o.describe_all();
        let lines: Vec<&str> = all.lines().collect();
        assert!(lines.contains(&"foldenable"));
        assert!(lines.contains(&"foldlevel=0"));
        assert!(lines.contains(&"noargtextobj"));
    }
}
