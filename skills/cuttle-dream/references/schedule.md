# schedule — optional nightly dream

Nothing in this file is installed by the skill or by the cuttle binary. The
daemon has no scheduler. A scheduled run is opt-in: the user fills in the
placeholders and installs one template. The clock time is 03:00 local.

`<repo>` is the repository to dream in. `<harness-dream-command>` is the
user's own headless agent invocation, pinned to the bound **named local**
model through the cuttle gateway, in non-interactive mode. This skill does
not pick a harness and does not pick a model id. Bind the dreamer first by
the rules in `SKILL.md` (`cuttle local`, `cuttle status --json`, `cuttle model list`).

A scheduled run passes `/dream --scheduled`. It writes
`.agents/dream/<YYYYMMDD>.md`, or one skip line in `.agents/dream/skipped.log`
when the cluster is busy. It exits 0 on that skip. It must not open a draft
pull request unless `~/.cuttle/dream-roles.json` sets `"output": "draft-pr"`.

## Headless run

1. Bind a named local model as in `SKILL.md`. Never `auto`, a tier name, or
   a cloud model.
2. From `<repo>`, run `<harness-dream-command>` non-interactively with the
   argument `/dream --scheduled`, pointed at that bound model through the
   gateway.
3. Read the log paths below. A busy cluster appends a skip line and does not
   unload, kill, or restart anything.

## macOS launchd

Save as `~/Library/LaunchAgents/local.cuttle-dream.plist` after replacing
`<repo>` and `<harness-dream-command>`.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>local.cuttle-dream</string>
  <key>ProgramArguments</key>
  <array>
    <string>/bin/sh</string><string>-lc</string>
    <string>cd <repo> && <harness-dream-command> "/dream --scheduled"</string>
  </array>
  <key>StartCalendarInterval</key>
  <dict><key>Hour</key><integer>3</integer><key>Minute</key><integer>0</integer></dict>
  <key>StandardOutPath</key><string>/tmp/cuttle-dream.log</string>
  <key>StandardErrorPath</key><string>/tmp/cuttle-dream.err</string>
</dict>
</plist>
```

Load it only after the placeholders are real:

```bash
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/local.cuttle-dream.plist
```

Stdout goes to `/tmp/cuttle-dream.log`. Stderr goes to `/tmp/cuttle-dream.err`.

## cron (Linux or macOS)

```cron
0 3 * * * cd <repo> && <harness-dream-command> "/dream --scheduled" >> /tmp/cuttle-dream.log 2>&1
```

The user adds that line to their crontab. Both streams append to
`/tmp/cuttle-dream.log`.
