//! The command registry: every action in Kestrel is a named [`Command`].
//!
//! The registry is the single place that knows command ids, titles and
//! categories. The keymap (see [`crate::keymap`]) binds keystrokes to
//! command *ids* without depending on this crate's registry, so a keymap
//! file can be loaded and validated independently; call
//! [`Keymap::unregistered_commands`](crate::Keymap::unregistered_commands)
//! against a registry to find bindings that point at unknown commands.
//!
//! ```
//! use kestrel_commands::{Category, Command, CommandRegistry};
//!
//! let mut registry = CommandRegistry::new();
//! registry
//!     .register(Command::new("editor.undo", "Undo", "editor"))
//!     .unwrap();
//! assert!(registry.get_by_str("editor.undo").is_some());
//! assert!(registry.get_by_str("editor.redo").is_none());
//! ```

use std::collections::HashMap;
use std::fmt;

/// A stable, namespaced command identifier such as `editor.undo`.
///
/// Ids are the wire-stable names used by keymap files, the command palette
/// and (eventually) the C ABI, so they must never be renamed casually.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CommandId(String);

impl CommandId {
    /// Creates an id from anything string-like.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the id is empty. Empty ids are rejected by the registry.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for CommandId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for CommandId {
    fn from(id: &str) -> Self {
        Self(id.to_string())
    }
}

impl From<String> for CommandId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl AsRef<str> for CommandId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for CommandId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// A palette grouping for commands, e.g. `editor`, `finder` or `terminal`.
///
/// Categories are free-form strings (not an enum) so user and extension
/// commands can introduce their own groupings without a core change.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Category(String);

impl Category {
    /// Creates a category from anything string-like.
    pub fn new(category: impl Into<String>) -> Self {
        Self(category.into())
    }

    /// The category as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Category {
    fn from(category: &str) -> Self {
        Self(category.to_string())
    }
}

impl From<String> for Category {
    fn from(category: String) -> Self {
        Self(category)
    }
}

impl AsRef<str> for Category {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for Category {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// A single named action: an id, a human-readable title for the command
/// palette, and a category grouping. An optional longer description can be
/// attached with [`Command::with_description`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// Stable namespaced id, e.g. `workbench.showCommands`.
    pub id: CommandId,
    /// Human-readable title shown in the command palette.
    pub title: String,
    /// Palette grouping, e.g. `editor`.
    pub category: Category,
    /// Optional longer description shown in the palette.
    pub description: Option<String>,
}

impl Command {
    /// Creates a command from an id, title and category.
    pub fn new(
        id: impl Into<CommandId>,
        title: impl Into<String>,
        category: impl Into<Category>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            category: category.into(),
            description: None,
        }
    }

    /// Attaches a longer palette description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

/// Why [`CommandRegistry::register`] rejected a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    /// The command id was empty.
    EmptyId,
    /// A command with this id is already registered.
    DuplicateId(CommandId),
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyId => write!(f, "command id must not be empty"),
            Self::DuplicateId(id) => write!(f, "duplicate command id: {id}"),
        }
    }
}

impl std::error::Error for RegisterError {}

/// An ordered set of commands, indexed by id.
///
/// Registration order is preserved (the palette lists commands in it) and
/// lookups by id are hash-map fast. There is no interior mutability and no
/// locking: in the editor the registry is built at startup and then read.
#[derive(Debug, Default)]
pub struct CommandRegistry {
    commands: Vec<Command>,
    index: HashMap<CommandId, usize>,
}

impl CommandRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry pre-populated with Kestrel's built-in commands.
    ///
    /// These ids are the defaults the default keymap
    /// ([`crate::Keymap::with_defaults`], asset
    /// `assets/keymaps/default.json`) binds against — with one
    /// exception: `vim.toNormalMode` is bound by the Vim layer
    /// (asset `assets/keymaps/vim.json`), which only applies when
    /// Vim mode is on.
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();
        for command in [
            Command::new("workbench.showCommands", "Show Commands", "workbench")
                .with_description("Open the command palette"),
            Command::new("finder.show", "Show File Finder", "finder"),
            Command::new("editor.find", "Find", "editor"),
            Command::new("editor.undo", "Undo", "editor"),
            Command::new("editor.redo", "Redo", "editor"),
            Command::new("editor.save", "Save", "file"),
            Command::new(
                "editor.openKeybindings",
                "Open Keyboard Shortcuts",
                "editor",
            ),
            Command::new("workbench.toggleTerminal", "Toggle Terminal", "terminal"),
            // Additions for the default keymap (issue #53): every command
            // below has a binding in `assets/keymaps/default.json`, except
            // `vim.toNormalMode`, which is bound by the Vim layer
            // (`assets/keymaps/vim.json`). Raw text input (typing, cut /
            // copy / paste) deliberately has no command here: UIKit and
            // the Vim engine own those keys, and binding them at this
            // layer would double-handle them.
            Command::new("editor.findNext", "Find Next", "editor"),
            Command::new("editor.findPrevious", "Find Previous", "editor"),
            Command::new("editor.replace", "Find and Replace", "editor"),
            Command::new("editor.goToLine", "Go to Line…", "editor"),
            Command::new("editor.selectAll", "Select All", "editor"),
            Command::new("editor.addCursorBelow", "Add Cursor Below", "editor"),
            Command::new("editor.addCursorAbove", "Add Cursor Above", "editor"),
            Command::new(
                "editor.selectAllOccurrences",
                "Select All Occurrences",
                "editor",
            )
            .with_description("Select every occurrence of the current word"),
            Command::new("editor.formatDocument", "Format Document", "editor"),
            Command::new("editor.toggleLineComment", "Toggle Line Comment", "editor"),
            Command::new("editor.saveAll", "Save All", "file"),
            Command::new("file.new", "New File", "file"),
            Command::new("workbench.closeTab", "Close Tab", "workbench"),
            Command::new("workbench.nextTab", "Next Tab", "workbench"),
            Command::new("workbench.previousTab", "Previous Tab", "workbench"),
            Command::new("workbench.showSettings", "Show Settings", "workbench"),
            Command::new("workbench.toggleWordWrap", "Toggle Word Wrap", "workbench"),
            Command::new("tasks.run", "Run Current Task", "tasks")
                .with_description("Build and run the current file's task"),
            Command::new("vim.toggleMode", "Toggle Vim Mode", "vim")
                .with_description("Toggle modal Vim editing"),
            Command::new("vim.toNormalMode", "Vim: Enter Normal Mode", "vim")
                .with_description("Leave insert, visual or replace mode for normal mode"),
        ] {
            registry
                .register(command)
                .expect("built-in command ids are unique and non-empty");
        }
        registry
    }

    /// Creates a registry with the built-in defaults plus every
    /// IdeaVim command spec (see [`ideavim_commands`]). This is the
    /// registry the shell builds when Vim mode is available, so the
    /// palette, keymap validation and `editor.moveLineDown`-style
    /// bindings from an ideavimrc resolve. Ids the defaults already
    /// register (e.g. `editor.saveAll`) are kept once, from the
    /// defaults.
    pub fn with_defaults_and_ideavim() -> Self {
        let mut registry = Self::with_defaults();
        registry.register_ideavim();
        registry
    }

    /// Registers every command from [`ideavim_commands`] that is not
    /// already registered. Returns how many were added. Registration
    /// order of existing commands is preserved; new commands append
    /// in spec order.
    pub fn register_ideavim(&mut self) -> usize {
        let mut added = 0;
        for command in ideavim_commands() {
            if self.register(command).is_ok() {
                added += 1;
            }
        }
        added
    }

    /// Registers a command.
    ///
    /// # Errors
    ///
    /// Returns [`RegisterError::EmptyId`] for an empty id and
    /// [`RegisterError::DuplicateId`] when the id is already registered;
    /// the registry is unchanged in both cases.
    pub fn register(&mut self, command: Command) -> Result<(), RegisterError> {
        if command.id.is_empty() {
            return Err(RegisterError::EmptyId);
        }
        if self.index.contains_key(&command.id) {
            return Err(RegisterError::DuplicateId(command.id));
        }
        self.index.insert(command.id.clone(), self.commands.len());
        self.commands.push(command);
        Ok(())
    }

    /// Looks up a command by id.
    pub fn get(&self, id: &CommandId) -> Option<&Command> {
        self.index.get(id).map(|&i| &self.commands[i])
    }

    /// Looks up a command by id string.
    pub fn get_by_str(&self, id: &str) -> Option<&Command> {
        self.index.get(id).map(|&i| &self.commands[i])
    }

    /// Whether a command with this id is registered.
    pub fn contains(&self, id: &CommandId) -> bool {
        self.index.contains_key(id)
    }

    /// Removes a command by id, preserving the order of the rest.
    /// Returns the removed command, if there was one.
    pub fn remove(&mut self, id: &CommandId) -> Option<Command> {
        let i = self.index.remove(id)?;
        let command = self.commands.remove(i);
        for (pos, rest) in self.commands.iter_mut().enumerate().skip(i) {
            self.index.insert(rest.id.clone(), pos);
        }
        Some(command)
    }

    /// Drops all commands.
    pub fn clear(&mut self) {
        self.commands.clear();
        self.index.clear();
    }

    /// All commands in registration order.
    pub fn commands(&self) -> &[Command] {
        &self.commands
    }

    /// Iterates over all commands in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &Command> {
        self.commands.iter()
    }

    /// Iterates over the commands in one category, in registration order.
    pub fn by_category<'a>(
        &'a self,
        category: &'a Category,
    ) -> impl Iterator<Item = &'a Command> + 'a {
        self.commands
            .iter()
            .filter(move |c| &c.category == category)
    }

    /// Number of registered commands.
    pub fn len(&self) -> usize {
        self.commands.len()
    }

    /// Whether no commands are registered.
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }
}

/// Every command id reachable from an IdeaVim config (`<Action>(…)`
/// mappings plus the buffer/window/vim history commands reachable
/// via `:ex`, `<C-^>`, `gt`/`gT` and `<C-w>` sequences), de-duplicated
/// in first-seen order (issue #207; ids/titles/categories mirror
/// PR #190's vim-side table so both layers agree).
///
/// Debugger, Copilot and blame entries are stubs: they register so
/// bindings resolve, and carry a "Not available yet" description
/// until their subsystems land.
pub fn ideavim_commands() -> Vec<Command> {
    fn mapped(id: &'static str, title: &'static str, category: &'static str) -> Command {
        Command::new(id, title, category)
    }
    fn stubbed(id: &'static str, title: &'static str, category: &'static str) -> Command {
        Command::new(id, title, category).with_description("Not available yet")
    }
    let mut commands: Vec<Command> = Vec::new();
    let mut push = |command: Command| {
        if !commands.iter().any(|c| c.id == command.id) {
            commands.push(command);
        }
    };
    for command in [
        mapped("editor.saveAll", "Save All", "file"),
        mapped("finder.show", "Show File Finder", "finder"),
        mapped("buffer.switcher", "Switch Buffer", "buffer"),
        mapped("buffer.recent", "Recent Files", "buffer"),
        mapped("buffer.newScratch", "New Scratch File", "buffer"),
        mapped("explorer.toggle", "Toggle Explorer", "explorer"),
        mapped("explorer.revealCurrent", "Reveal in Explorer", "explorer"),
        mapped("workbench.toggleTerminal", "Toggle Terminal", "terminal"),
        mapped("buffer.closeOthers", "Close Other Buffers", "buffer"),
        mapped("buffer.togglePin", "Pin Buffer", "buffer"),
        mapped("buffer.closeUnpinned", "Close Unpinned Buffers", "buffer"),
        mapped("buffer.closeToLeft", "Close Buffers to the Left", "buffer"),
        mapped(
            "buffer.closeToRight",
            "Close Buffers to the Right",
            "buffer",
        ),
        mapped("search.project", "Search in Project", "search"),
        mapped("editor.find", "Find", "editor"),
        mapped("search.replaceProject", "Replace in Project", "search"),
        mapped("symbol.documentSymbols", "File Structure", "symbol"),
        mapped("symbol.workspaceSymbols", "Go to Symbol", "symbol"),
        mapped("workbench.showCommands", "Show Commands", "workbench"),
        mapped("lsp.gotoDefinition", "Go to Definition", "lsp"),
        mapped("lsp.gotoImplementation", "Go to Implementation", "lsp"),
        mapped("lsp.gotoTypeDefinition", "Go to Type Definition", "lsp"),
        mapped("lsp.references", "Find Usages", "lsp"),
        mapped("lsp.hover", "Show Hover", "lsp"),
        mapped("lsp.signatureHelp", "Signature Help", "lsp"),
        mapped("lsp.codeActions", "Code Actions", "lsp"),
        mapped("lsp.rename", "Rename Symbol", "lsp"),
        mapped("lsp.format", "Format", "lsp"),
        mapped("lsp.organizeImports", "Organize Imports", "lsp"),
        mapped("outline.toggle", "Toggle Outline", "symbol"),
        mapped("diagnostics.showDetail", "Show Diagnostic", "diagnostics"),
        mapped("diagnostics.next", "Next Diagnostic", "diagnostics"),
        mapped("diagnostics.previous", "Previous Diagnostic", "diagnostics"),
        mapped("diagnostics.togglePanel", "Toggle Problems", "diagnostics"),
        mapped("search.toggleResults", "Toggle Search Results", "search"),
        mapped("window.splitBelow", "Split Below", "window"),
        mapped("window.splitRight", "Split Right", "window"),
        mapped("window.toggleMaximize", "Maximize Split", "window"),
        mapped("git.togglePanel", "Toggle Git Panel", "git"),
        mapped("git.commitPanel", "Commit Panel", "git"),
        mapped("git.log", "Git Log", "git"),
        mapped("git.fileHistory", "File History", "git"),
        stubbed("git.toggleBlame", "Toggle Blame", "git"),
        mapped("git.diffFile", "Diff File", "git"),
        mapped("git.nextHunk", "Next Hunk", "git"),
        mapped("git.previousHunk", "Previous Hunk", "git"),
        mapped("task.run", "Run", "task"),
        mapped("task.choose", "Choose Configuration", "task"),
        stubbed("debug.resume", "Resume Debugger", "debug"),
        stubbed("debug.toggleBreakpoint", "Toggle Breakpoint", "debug"),
        stubbed("debug.editBreakpoint", "Edit Breakpoint", "debug"),
        stubbed("debug.runToCursor", "Run to Cursor", "debug"),
        stubbed("debug.stepInto", "Step Into", "debug"),
        stubbed("debug.stepOut", "Step Out", "debug"),
        stubbed("debug.stepOver", "Step Over", "debug"),
        stubbed("debug.pause", "Pause Debugger", "debug"),
        mapped("task.cancel", "Cancel Task", "task"),
        mapped("task.toggleOutput", "Toggle Run Output", "task"),
        stubbed("debug.evaluate", "Evaluate Expression", "debug"),
        mapped("task.runContext", "Run Context", "task"),
        stubbed("ai.chat", "Copilot Chat", "ai"),
        stubbed("ai.inlineChat", "Copilot Inline Chat", "ai"),
        stubbed("ai.status", "Copilot Status", "ai"),
        stubbed("ai.settings", "Copilot Settings", "ai"),
        mapped("completion.accept", "Accept Completion", "completion"),
        mapped(
            "completion.acceptWord",
            "Accept Completion Word",
            "completion",
        ),
        mapped(
            "completion.acceptLine",
            "Accept Completion Line",
            "completion",
        ),
        mapped("completion.trigger", "Trigger Completion", "completion"),
        mapped("completion.next", "Next Completion", "completion"),
        mapped("completion.previous", "Previous Completion", "completion"),
        mapped("workbench.toggleZen", "Toggle Zen Mode", "workbench"),
        mapped("editor.moveLineDown", "Move Line Down", "editor"),
        mapped("editor.moveLineUp", "Move Line Up", "editor"),
    ] {
        push(command);
    }
    // Non-`<Action>` commands reachable via `:ex`, `<C-^>`,
    // `gt`/`gT` and `<C-w>` sequences.
    for (id, title, category) in [
        ("buffer.alternate", "Alternate Buffer", "buffer"),
        ("buffer.close", "Close Buffer", "buffer"),
        ("buffer.previousTab", "Previous Tab", "buffer"),
        ("buffer.nextTab", "Next Tab", "buffer"),
        ("buffer.firstTab", "First Tab", "buffer"),
        ("buffer.lastTab", "Last Tab", "buffer"),
        ("window.focusLeft", "Focus Split Left", "window"),
        ("window.focusDown", "Focus Split Below", "window"),
        ("window.focusUp", "Focus Split Above", "window"),
        ("window.focusRight", "Focus Split Right", "window"),
        ("window.close", "Close Split", "window"),
        ("window.cycleFocus", "Focus Next Split", "window"),
        ("vim.commandHistory", "Command History", "vim"),
        ("vim.searchHistory", "Search History", "vim"),
        ("vim.showRegisters", "Show Registers", "vim"),
        ("vim.showJumps", "Show Jumps", "vim"),
        ("vim.showMarks", "Show Marks", "vim"),
        ("vim.listMappings", "List Mappings", "vim"),
        ("vim.listLeaderMappings", "List Leader Mappings", "vim"),
        ("vim.clearSearchHighlight", "Clear Search Highlight", "vim"),
        ("editor.toggleLineNumbers", "Toggle Line Numbers", "editor"),
        (
            "editor.toggleRelativeLineNumbers",
            "Toggle Relative Line Numbers",
            "editor",
        ),
        ("editor.toggleWrap", "Toggle Wrap", "editor"),
    ] {
        push(Command::new(id, title, category));
    }
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(id: &str) -> Command {
        Command::new(id, id, "editor")
    }

    #[test]
    fn register_get_and_duplicate() {
        let mut r = CommandRegistry::new();
        r.register(cmd("editor.undo")).unwrap();
        assert_eq!(r.get_by_str("editor.undo").unwrap().title, "editor.undo");
        assert!(r.contains(&CommandId::new("editor.undo")));
        assert_eq!(
            r.register(cmd("editor.undo")),
            Err(RegisterError::DuplicateId(CommandId::new("editor.undo")))
        );
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn empty_id_rejected() {
        let mut r = CommandRegistry::new();
        assert_eq!(r.register(cmd("")), Err(RegisterError::EmptyId));
        assert!(r.is_empty());
    }

    #[test]
    fn remove_preserves_order_and_index() {
        let mut r = CommandRegistry::new();
        for id in ["a.one", "a.two", "a.three"] {
            r.register(cmd(id)).unwrap();
        }
        let removed = r.remove(&CommandId::new("a.two")).unwrap();
        assert_eq!(removed.id.as_str(), "a.two");
        let ids: Vec<&str> = r.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["a.one", "a.three"]);
        assert!(r.get_by_str("a.three").is_some());
        assert!(r.remove(&CommandId::new("a.two")).is_none());
    }

    #[test]
    fn by_category_filters_in_order() {
        let mut r = CommandRegistry::new();
        r.register(Command::new("e.one", "One", "editor")).unwrap();
        r.register(Command::new("f.one", "One", "finder")).unwrap();
        r.register(Command::new("e.two", "Two", "editor")).unwrap();
        let editor = Category::new("editor");
        let titles: Vec<&str> = r.by_category(&editor).map(|c| c.title.as_str()).collect();
        assert_eq!(titles, ["One", "Two"]);
    }

    #[test]
    fn ideavim_specs_register_without_duplicates() {
        let specs = ideavim_commands();
        assert!(!specs.is_empty());
        let mut ids: Vec<&str> = specs.iter().map(|c| c.id.as_str()).collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total, "spec ids are unique");
        for c in &specs {
            assert!(!c.id.is_empty() && !c.title.is_empty());
        }

        // Empty registry takes every spec exactly once.
        let mut r = CommandRegistry::new();
        assert_eq!(r.register_ideavim(), total);
        assert_eq!(r.len(), total);
        assert_eq!(r.register_ideavim(), 0, "second registration adds none");
        // Move-line bindings from an ideavimrc resolve.
        assert_eq!(
            r.get_by_str("editor.moveLineDown").unwrap().title,
            "Move Line Down"
        );
        assert!(r.get_by_str("editor.moveLineUp").is_some());
        // Stubs are registered but marked unavailable.
        let blame = r.get_by_str("git.toggleBlame").unwrap();
        assert_eq!(blame.description.as_deref(), Some("Not available yet"));
    }

    #[test]
    fn ideavim_specs_merge_with_defaults() {
        let defaults = CommandRegistry::with_defaults();
        let specs = ideavim_commands();
        let overlap = specs.iter().filter(|c| defaults.contains(&c.id)).count();
        let expected_added = specs.len() - overlap;
        let r = CommandRegistry::with_defaults_and_ideavim();
        assert_eq!(r.len(), defaults.len() + expected_added);
        for c in &specs {
            assert!(r.contains(&c.id), "missing {}", c.id.as_str());
        }
        // Defaults keep their titles for shared ids.
        assert_eq!(r.get_by_str("editor.saveAll").unwrap().title, "Save All");
    }

    #[test]
    fn defaults_are_registered() {
        let r = CommandRegistry::with_defaults();
        assert!(r.get_by_str("workbench.showCommands").is_some());
        assert!(!r.is_empty());
        for c in r.iter() {
            assert!(!c.id.is_empty());
            assert!(!c.title.is_empty());
        }
    }

    #[test]
    fn id_and_category_string_conversions() {
        let id = CommandId::new("editor.undo");
        assert_eq!(id.as_str(), "editor.undo");
        assert_eq!(id.to_string(), "editor.undo");
        assert_eq!(AsRef::<str>::as_ref(&id), "editor.undo");
        assert_eq!(std::borrow::Borrow::<str>::borrow(&id), "editor.undo");
        assert_eq!(CommandId::from("editor.undo"), id);
        assert_eq!(CommandId::from("editor.undo".to_string()), id);
        assert!(!id.is_empty());
        assert!(CommandId::new("").is_empty());

        let category = Category::new("editor");
        assert_eq!(category.as_str(), "editor");
        assert_eq!(category.to_string(), "editor");
        assert_eq!(AsRef::<str>::as_ref(&category), "editor");
        assert_eq!(std::borrow::Borrow::<str>::borrow(&category), "editor");
        assert_eq!(Category::from("editor"), category);
        assert_eq!(Category::from("editor".to_string()), category);
    }

    #[test]
    fn with_description_preserves_identity_fields() {
        let plain = Command::new("editor.undo", "Undo", "editor");
        assert_eq!(plain.description, None);
        let described = plain.clone().with_description("Undo the last edit");
        assert_eq!(described.id, plain.id);
        assert_eq!(described.title, plain.title);
        assert_eq!(described.category, plain.category);
        assert_eq!(described.description.as_deref(), Some("Undo the last edit"));
    }

    #[test]
    fn register_error_display_and_source() {
        assert_eq!(
            RegisterError::EmptyId.to_string(),
            "command id must not be empty"
        );
        let dup = RegisterError::DuplicateId(CommandId::new("editor.undo"));
        assert_eq!(dup.to_string(), "duplicate command id: editor.undo");
        assert!(std::error::Error::source(&RegisterError::EmptyId).is_none());
        assert!(std::error::Error::source(&dup).is_none());
    }

    #[test]
    fn clear_empties_and_allows_reregistration() {
        let mut r = CommandRegistry::new();
        r.register(cmd("editor.undo")).unwrap();
        r.register(cmd("editor.redo")).unwrap();
        assert_eq!(r.len(), 2);
        r.clear();
        assert!(r.is_empty());
        assert_eq!(r.len(), 0);
        assert!(r.commands().is_empty());
        assert!(!r.contains(&CommandId::new("editor.undo")));
        assert_eq!(r.get_by_str("editor.undo"), None);
        // The same id registers cleanly after a clear.
        r.register(cmd("editor.undo")).unwrap();
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn commands_slice_and_iter_agree() {
        let r = CommandRegistry::with_defaults();
        let via_slice: Vec<&CommandId> = r.commands().iter().map(|c| &c.id).collect();
        let via_iter: Vec<&CommandId> = r.iter().map(|c| &c.id).collect();
        assert_eq!(via_slice, via_iter);
        assert_eq!(via_slice.len(), r.len());
    }
}
