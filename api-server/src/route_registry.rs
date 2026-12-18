//! Small route-name registry used to reject duplicate route names at
//! registration time (Issue #1779).
//!
//! `AppState` keeps a concurrent copy for the production router; this
//! standalone type is useful for configuration builders and tests.

use std::{collections::HashMap, fmt};

/// Error returned when a route name is already registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateRouteName {
    pub name: String,
    pub existing_path: String,
    pub new_path: String,
}

impl fmt::Display for DuplicateRouteName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "route name '{}' is already registered for {} (attempted {})",
            self.name, self.existing_path, self.new_path
        )
    }
}

impl std::error::Error for DuplicateRouteName {}

/// Maps route names to paths and rejects duplicate names.
#[derive(Debug, Clone, Default)]
pub struct RouteRegistry {
    paths: HashMap<String, String>,
}

impl RouteRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `name` for `path`.
    pub fn register(
        &mut self,
        path: impl Into<String>,
        name: impl Into<String>,
    ) -> Result<(), DuplicateRouteName> {
        let path = path.into();
        let name = name.into();
        if let Some(existing_path) = self.paths.get(&name) {
            return Err(DuplicateRouteName {
                name,
                existing_path: existing_path.clone(),
                new_path: path,
            });
        }
        self.paths.insert(name, path);
        Ok(())
    }

    /// Returns the path registered for `name`.
    pub fn path_for(&self, name: &str) -> Option<&str> {
        self.paths.get(name).map(String::as_str)
    }

    /// Returns all `(name, path)` pairs.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.paths
            .iter()
            .map(|(name, path)| (name.as_str(), path.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::RouteRegistry;

    #[test]
    fn rejects_duplicate_names() {
        let mut registry = RouteRegistry::new();
        registry.register("/users", "get_users").unwrap();
        assert!(registry.register("/admins", "get_users").is_err());
    }
}
