use crate::config::Config;

/// Is this Tumblr username on the invite list? Case-insensitive (the list is stored lowercase).
pub fn is_allowed(cfg: &Config, name: &str) -> bool {
    cfg.allowed_tumblr_names.contains(&name.to_lowercase())
}
