# Contributing to sysview

Thanks for looking. You can help without writing Rust: try the dashboard on an old tablet or with a screen reader, test on hardware we don't have, fix a sentence, report a wrong number.

## Find something to do

- [Good first issues](https://github.com/OCEANOFANYTHING/sysview/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22): small, with the files to start in and how to test them.
- [Help wanted](https://github.com/OCEANOFANYTHING/sysview/issues?q=is%3Aissue+is%3Aopen+label%3A%22help+wanted%22): bigger, or needs hardware we don't have.
- Found a bug or have an idea? [Open an issue](https://github.com/OCEANOFANYTHING/sysview/issues/new/choose) before you write a lot of code, so nobody builds something that can't be merged.

To take an issue, write "I'll take this" in it. It is yours for 14 days. After that somebody else may ask for it. If you get stuck, say so in the issue. That is fine, and it helps the next person.

## Set up

You need stable [Rust](https://rustup.rs), 1.95 or newer. You don't need a server: the dashboard runs on your own computer at `http://127.0.0.1:8080/`, and it is two HTML files without a build step.

```bash
git clone https://github.com/<you>/sysview
cd sysview
cargo run -- serve
```

| You are changing | Folder | Run before you open a pull request |
| --- | --- | --- |
| Dashboard and fleet page (no Rust) | `web` | `cargo run -- serve` to see it, then `cargo test --locked` |
| Numbers read from the system | `src/collect.rs` | `cargo test --locked`, and compare with the system's own tool |
| Web server, keys, alerts, `/metrics` | `src/serve.rs`, `src/keys.rs` | `cargo test --locked` |
| Commands and what they print | `src/main.rs`, `src/render.rs`, `src/top.rs` | `cargo test --locked` |
| Running as a service, updating | `src/service.rs`, `src/update.rs`, `scripts` | `cargo test --locked`, and one real install on that system |
| Project website | `site` | open `site/index.html` in a browser |
| Guide | the [README](README.md) and [`docs`](docs) | nothing to run |

For any Rust change, also run `cargo fmt -- --check` and `cargo clippy --all-targets -- -D warnings`. `bash scripts/check-gate.sh` runs all of it in one go. The automatic checks run the same commands on Linux, Windows and macOS.

How the parts fit together is in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

## Open a pull request

1. Fork the repository and make a branch in your fork.
2. Change one thing per pull request. Small ones get reviewed first.
3. Add or change a test when you change behaviour.
4. For anything visible, add a screenshot from before and after. Use `serve --public`, which hides listening ports and process owners, and cover computer names, addresses and tokens.
5. Fill in the short form that opens with the pull request.

A few rules keep the tool safe:

- sysview stays small, because it runs all day on small servers. If your change adds memory, processor time or file size, say how much.
- Never show an invented number. If a system can't tell us a value, leave it out.
- The dashboard is plain ES5 without flexbox or grid, so it still works on old tablets. It loads nothing from other servers.
- Changes to tokens, keys, `--public` or updating need an issue first, and they take longer to review.
- Nothing may send data anywhere the user didn't set up. A new crate needs a reason in the pull request.
- A large or risky feature goes in switched off, behind an option, until people have tried it.
- AI tools are fine. Say that you used one, read every line yourself and test it. We close pull requests that nobody has run.

## What happens next

1. The first time you contribute, a maintainer starts the automatic checks by hand.
2. We read the change and try it. For numbers we compare with the system's own tools, on a real computer where we have one.
3. We answer within 7 days, with a yes, with questions, or with a no and the reason.
4. Every merged pull request becomes one commit on `main`, so a change that causes trouble can be taken out again without touching the others.
5. Your change ships in the next release, and the release notes name you.

## Credit

There is no money in this today. What you get is credit, for code and also for testing, design, translation and documentation: in the release notes, in the contributors list in the [README](README.md#contributors), and on the [ScriptXeno](https://scriptxeno.github.io) blog.

We only list people who say yes. Choose the name and link in the pull request form, and ask us at any time to change or remove them.

## Licence

sysview is free under the [MIT licence](LICENSE). By contributing you agree that your work is published under the same licence. You keep the copyright, and there is no agreement to sign.

## Security problems

Please don't open a public issue. Follow [SECURITY.md](SECURITY.md).

## Behaviour

The [code of conduct](CODE_OF_CONDUCT.md) applies everywhere in this project.
