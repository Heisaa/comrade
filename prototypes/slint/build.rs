fn main() {
    // The dark Fluent style, so the list's scroll bar suits the dark palette
    // whatever the desktop's colour scheme is.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("compiling ui/app.slint");
}
