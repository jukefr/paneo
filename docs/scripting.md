# Scripting, CLI, and JSON-RPC

## Session CLI

```bash
paneo                        # attach to existing session or start "main"
paneo new -s work            # create and attach to a named session
paneo new -s build -d        # create a detached background session
paneo ls                     # list active sessions (add --json for scripts)
paneo attach work            # reattach to a session (alias: paneo a)
paneo kill build             # kill a session and all of its panes
paneo cwd                    # print the active pane's tracked working directory
paneo cwd ~/Projects/app     # pin the active pane's tracked CWD manually (alias: paneo cd)
paneo cwd -s work /srv/app   # pin CWD for a specific session
paneo record                 # toggle bug-report session recording on/off
paneo record start --note "window resize issue"
paneo record note "pressed backspace here"
paneo record stop --note "spawned extra lines"
paneo record list            # list saved recordings
paneo record inspect <file>  # summarize sizes, modes, and event timeline
paneo reload-server          # hot-reload the daemon binary in place
paneo upgrade                # rebuild/install via cargo and hot-reload in place
paneo kill-server            # stop the background daemon
```

## Controlling sessions (`paneo ctl`)

```bash
paneo ctl -s work split
paneo ctl -s work split --down
paneo ctl -s work new-tab
paneo ctl -s work rename-tab api
paneo ctl -s work set-cwd ~/Projects/api
paneo ctl -s work send-keys $'cargo test\r'
paneo ctl -s work action toggle_float
paneo ctl reload-config
paneo ctl reload-server
paneo ctl --json ping
```

Pass `--socket <path>` or set `PANEO_SOCKET` to target a non-default daemon socket (useful for scripts or isolated test instances).

## JSON-RPC socket protocol

External tools can send newline-delimited JSON-RPC requests directly over the daemon Unix socket (default `$XDG_RUNTIME_DIR/paneo/default.sock`):

```json
{"id": 1, "method": "session.list", "params": {}}
```

Supported methods:

- `server.ping`
- `server.reload` (`binary_path` optional)
- `server.shutdown`
- `session.list`
- `session.new` (`name`, `cwd`, `cols`, `rows` optional)
- `session.kill` (`name`)
- `pane.split` (`session`, `axis`: `"right"` or `"down"`)
- `pane.send_keys` (`session`, `keys`)
- `pane.set_cwd` (`path`; `session`, `pane_id`, `base_dir` optional)
- `pane.get_cwd` (`session`, `pane_id` optional)
- `record.start` (`session`, `pane_id`, `output`, `note`, `include_pty_output` optional)
- `record.stop` (`note` optional)
- `record.note` (`text`)
- `record.status`
- `pane.adopt_begin` / `pane.adopt_finish` / `pane.adopt_abort`
- `tab.new` (`session`)
- `tab.rename` (`session`, `name`)
- `action.run` (`session`, `action`)
- `config.reload`

## Shell completions

`paneo` generates completion scripts for `bash`, `zsh`, `fish`, `elvish`, and `powershell`, including dynamic completion for live session names, `grab` PIDs, and `ctl action` names:

```bash
paneo completions bash --install
paneo completions zsh --install
paneo completions fish --install
```
