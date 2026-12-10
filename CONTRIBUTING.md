# Contributing to descale

Thanks for helping make Rust builds cheaper. Bug reports, ideas, documentation fixes and pull requests are all welcome.

## Report a bug or suggest a feature

Open an issue and pick the matching template. For a bug, the most useful details are

- the output of `descale --version`, your operating system and your file system (APFS, btrfs, XFS, ext4 and so on),
- the output of `cargo --version` and `rustc --version`,
- the command you ran, what you expected and what happened,
- for wrong sizes or wrong deletions, the output of the same command with `--json`.

Never paste secrets. Report security problems privately, see [SECURITY.md](SECURITY.md).

## Set up a development environment

You need a Rust toolchain of version 1.85 or newer and git.

```sh
git clone https://github.com/Niox1337/descale
cd descale
cargo build
cargo test
```

Before you open a pull request, run the same checks as CI.

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo check --locked   # with Rust 1.85, the minimum supported version
```

Copy-on-write behavior depends on the file system, so tests that need reflinks skip themselves where the file system cannot share blocks. If you change cloning, sharing detection or sweeping, please also try the change on a real repository with several worktrees and say what you tried in the pull request.

## Make a change

- Keep a pull request focused on one change and describe the problem it solves.
- Add a test when you fix a bug or change behavior. Tests that check something valuable are better than many tests that check little.
- Anything that deletes files must stay conservative. descale keeps whatever it cannot prove stale, and a change must not weaken that.
- Do not use let-chains or other features newer than Rust 1.85.
- Write commit messages in the form `type: subject`, for example `fix: keep units that a lock file marks as in use`. Common types are `feat`, `fix`, `docs`, `test`, `refactor` and `chore`.
- Update the README or [docs/commands.md](docs/commands.md) when a command's behavior changes.

## Code of conduct

Everyone taking part is expected to follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

By contributing you agree that your work is licensed under the same terms as the project, which are MIT or Apache-2.0 at your option.
