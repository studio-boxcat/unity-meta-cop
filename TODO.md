# TODO

- **Cargo.toml crates.io metadata.** No `repository` / `keywords` / `categories`. Add when (if) this goes to crates.io; matches the unity-path-rules sub-crate shape.
- **Packages/ coverage in unit tests.** `tests/` only exercise `Assets/`-rooted paths. Pairing/synth logic is path-agnostic so risk is low, but a `Packages/com.x.y/Foo.cs` case would lock it. (Smoke-tested manually against meow-tower at ship time.)
- **Filesystem-touching integration test.** `apply_fixes` writes files and shells out to `git add` / `git rm`; the current suite covers only the planning phase (`build_plan`). A tempdir + `git init` end-to-end test covering one synth + one orphan-remove would catch path-resolution / toplevel-anchoring regressions.
