//! Release version. Packaging sets `GN_DRIVE_VERSION` when it compiles; any
//! other build says "dev".

pub const CURRENT: &str = match option_env!("GN_DRIVE_VERSION") {
    Some(version) => version,
    None => "dev",
};
