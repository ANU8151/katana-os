# Completion and terminal UI

Completions are generated locally from the command model. The dashboard needs a node connection and an interactive terminal.

[Global options](../CLI.md#global-options) apply throughout. Each syntax line uses the compiled Clap usage. Local arguments appear below it. `-h, --help` prints help at each level. Expected results describe what to check, including the empty case where relevant.

**Source** [completion.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/completion.rs), [mod.rs](https://github.com/ANU8151/katana-os/blob/main/crates/katanactl/src/commands/mod.rs).

## `katanactl completion`

Generate shell completions.

```text
katanactl completion [OPTIONS] <COMMAND>
```

| Argument | Short | Type | Required | Default | Meaning |
| --- | --- | --- | --- | --- | --- |
| `<COMMAND>` | — | subcommand | yes | — | Choose a child below. Pass its arguments after the name. |
| `help [COMMAND]...` | — | subcommand path | no | this group | Print help for this group or a descendant and exit. |

| Command | Purpose |
| --- | --- |
| [`completion bash`](terminal.md#katanactl-completion-bash) | Generate Bash completions |
| [`completion zsh`](terminal.md#katanactl-completion-zsh) | Generate Zsh completions |
| [`completion fish`](terminal.md#katanactl-completion-fish) | Generate Fish completions |

```bash
katanactl completion --help
katanactl completion help bash
```

**Check:** The help screen lists the children and their usage. Choose the current shell. Redirect stdout to the appropriate completion file and source it in a new shell. Review the path before replacing an existing file.

## `katanactl completion bash`

Generate Bash completions.

```text
katanactl completion bash [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl completion bash > katana.bash
```

**Check:** Verify for a Bash completion script, then source the reviewed file with `source ./katana.bash`. Regenerate it after a CLI upgrade.

## `katanactl completion zsh`

Generate Zsh completions.

```text
katanactl completion zsh [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl completion zsh > _katanactl
```

**Check:** Expect a Zsh completion function. Put the file in a directory on `fpath` before running `compinit`. Check permissions if Zsh rejects that directory.

## `katanactl completion fish`

Generate Fish completions.

```text
katanactl completion fish [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl completion fish > katana.fish
```

**Check:** Expect Fish `complete` statements. Load with `source ./katana.fish` from Fish or install as `katanactl.fish` in your user completions directory.

## `katanactl tui`

Open the interactive Katana terminal UI.

**Alias:** `katanactl dashboard` accepts the same arguments.

```text
katanactl tui [OPTIONS]
```

No local arguments. See [shared options](../CLI.md#global-options).

```bash
katanactl tui
```

**Check:** Expect an interactive screen. Launch in a real terminal connected to a reachable node. Use the on-screen keys to navigate and exit before redirecting terminal output.
