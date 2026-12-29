const ALLOWED_MODULES: &[&str] = &[
    "json",
    "re",
    "yaml",
    "time",
    "math",
    "random",
    "secrets",
    "datetime",
    "statistics",
    "collections",
    "itertools",
    "functools",
    "decimal",
    "fractions",
    "csv",
    "io",
    "base64",
    "dekopon_numeric",
    #[cfg(feature = "tables")]
    "dekopon_tables",
    #[cfg(feature = "http")]
    "dekopon_requests",
    #[cfg(feature = "http")]
    "dekopon_subshell",
];
