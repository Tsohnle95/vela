# Vela

When I started learning web development in 2024, VS Code was my jam. It was also the only editor I knew.

One of my favourite things about working with a coding agent was being able to poke around in the same project while it worked. I’d have a file open, watch the agent make a change and jump in to write some of it myself. I wanted to keep doing that regardless of which AI provider I was using.

So I built my own editor for macOS.

![Vela with the project files on the left, a JavaScript controller in the editor and an OpenCode conversation on the right](docs/assets/native-overview.png)

## How I work in Vela

Most of the time I keep the conversation over on the right. I can split the editor, check the Git diff one file at a time, run tests in the terminal and open the site I’m working on in the built-in browser.

Sometimes I just want to talk through a problem. **Agent Mode** gives the conversation the whole window. You can also tile up to eight sessions, each with its own model, draft and history.

[Watch me fix a playback timer in Vela](https://tsohnle95.github.io/vela.html)

## Run it on your Mac

This version uses **OpenCode V2**. You’ll need Rust and the OpenCode executable on your `PATH`. You can also set `VELA_OPENCODE_BINARY` to its location. Configure the provider you want to use in OpenCode.

From the root of this repo, point Vela at a project you want to open.

```sh
cargo run -p vela -- --workspace /path/to/your/project
```

If you’d like an app you can keep in the Dock, run `bash scripts/release-app.sh` and drag the app from Finder into Applications.

Vela keeps settings and sessions on your Mac. Where your prompts go depends on the provider you choose.

## Working on Vela

I wrote Vela in Rust using GPUI. It’s still early, particularly around VoiceOver, input methods and browser isolation.

`bash scripts/dev-app.sh` opens a debug build with a separate profile. Run `bash scripts/verify.sh` to check your changes.

[Development guide](docs/development.md) · [How the editor fits together](docs/architecture.md)
