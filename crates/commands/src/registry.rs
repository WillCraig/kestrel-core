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
    fn defaults_are_registered() {
        let r = CommandRegistry::with_defaults();
        assert!(r.get_by_str("workbench.showCommands").is_some());
        assert!(!r.is_empty());
        for c in r.iter() {
            assert!(!c.id.is_empty());
            assert!(!c.title.is_empty());
        }
    }
}
