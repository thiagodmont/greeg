//! Path-valued environment variables. An empty value counts as unset, so a
//! path is never built relative to the working directory by accident.

use std::path::PathBuf;

/// The variable's value as a path; `None` when it is unset or empty.
pub fn path_var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_var_treats_empty_as_unset_and_keeps_other_values() {
        let name = "GREEG_TEST_PATH_VAR_ENV_RS";
        // SAFETY: the name is unique to this test, so no other thread reads it.
        unsafe {
            std::env::remove_var(name);
            assert_eq!(path_var(name), None);
            std::env::set_var(name, "");
            assert_eq!(path_var(name), None);
            std::env::set_var(name, "rel/dir");
            assert_eq!(path_var(name), Some(PathBuf::from("rel/dir")));
            std::env::set_var(name, "/abs");
            assert_eq!(path_var(name), Some(PathBuf::from("/abs")));
            std::env::remove_var(name);
        }
    }
}
