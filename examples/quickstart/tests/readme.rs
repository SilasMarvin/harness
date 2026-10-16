#[test]
fn readme_quickstart_is_this_program() {
    let readme = include_str!("../../../README.md");
    let program = include_str!("../src/main.rs");
    assert!(
        readme.contains(&format!("```rust\n{program}```")),
        "README.md step 3 differs from src/main.rs"
    );
}
