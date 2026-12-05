# Choosing the host

One machine **hosts** tr3x: it runs Rex's server and `tr3x sync`, and every thread's pane is a
process there. Every other device is a **client**: it needs only the Rex app, attached to the
host. T3 runs the agents on whichever machine each project lives on; the host only draws them.

```
host (Mac or Linux)                       clients (any Rex app)
  Rex server + tr3x sync                   attach to the host's address
  T3 here, and T3 on other machines
  paired with it
```

Pick a machine that stays on. Agents on a machine stop when its own T3 quits; threads on the host
keep running while every client is closed.

## Make a machine the host

Run the installer on it (T3 must be running there; `t3 up` keeps it up without the app):

```sh
curl -fsSL https://raw.githubusercontent.com/macnason/tr3x/master/install.sh | sh
```

- **Mac:** Rex is the app, and sync starts with it.
- **Linux:** the installer keeps Rex's server as a systemd user service, on your tailnet as its
  own HTTPS device (`<host>-rex`). The first time, approve that device in your Tailscale account;
  the installer prints the link, then the address. Run `loginctl enable-linger $USER` so it
  outlives your login.

## Attach a client

On the host, `rex server tailscale pair` shows a QR code for its tailnet address (the Linux
installer shows it once). In Rex on a phone or iPad, **Pair via QR Code** and scan it. On a Mac:
the globe at the bottom of the sidebar → **Add Remote Host** → the address it printed. The host
then shows in the sidebar and in **Filter Hosts**.

`rex hosts add` only saves an address; it doesn't attach the app. To check, run
`rex -S <address> client ls` and look for the app.

## Other machines that run T3

`tr3x pair` on the host finds them on your tailnet and pairs each (over SSH, or with one command
to run there). Their threads join the host's session, labelled with the machine's name.

## Move the host

1. **Old host:** `tr3x uninstall`. On Linux also `systemctl --user disable --now rex-server`,
   and remove its `-rex` device in Tailscale.
2. **New host:** run the installer, then `tr3x pair` for the machines the old host followed.
3. **Clients:** remove the old host (**Remove Host…**), add the new one.

A machine that stays a client must not run tr3x: a second install gives it a session of its
own, and its threads show twice, under **This Mac** and under the host.

## App or headless

tr3x works the same with either. It talks to T3's server, not its window.

| | Runs T3 | Agents stop when |
| --- | --- | --- |
| **The app** | T3 Code's own server, while it's open | you quit the app |
| **Headless** | `t3 up`: a background service (launchd or systemd) | the machine sleeps or shuts down |

Both keep their data in `~/.t3`, so run one at a time. To use the app when you're at the Mac
and the service the rest of the time, run this on a Mac. It stops the service while T3 Code is
open and starts it again once you quit:

```sh
#!/bin/sh
# t3-switch: T3 Code app while it's open, the background service otherwise.
label=com.t3tools.t3code.service
domain="gui/$(id -u)"
plist="$HOME/Library/LaunchAgents/$label.plist"
while :; do
  if pgrep -qf '/T3 Code[^/]*\.app/Contents/MacOS/'; then
    launchctl print "$domain/$label" >/dev/null 2>&1 && launchctl bootout "$domain/$label"
  else
    launchctl print "$domain/$label" >/dev/null 2>&1 || launchctl bootstrap "$domain" "$plist"
  fi
  sleep 5
done
```

Run `t3 up` once first so the service's plist exists. Keep the script running with a LaunchAgent
of your own (`RunAtLoad` and `KeepAlive`). tr3x reconnects on its own after each switch, and the
threads carry on.

## Pictures from another device

Paste or drop a picture into Reply from any device. Rex 1853 and later copy it to the machine the
pane runs on and paste its path there, and Reply attaches the picture. When Rex passes ⌘V on
as a key instead (a clipboard its paste can't use, such as a WebP screenshot), Reply reads this
Mac's clipboard itself, or asks Rex on the other device to paste again.

## When something looks wrong

- **Panes are bare shell prompts** after the host's Rex server restarted: close the host's
  **T3 Code** session (`rex -S <address> kill "T3 Code"`); sync rebuilds every pane. Closing
  every window at once settles nothing.
- **A client sees no host:** the app isn't attached. Add it in the app, then `client ls`.
- **Git over SSH fails on a headless host** that signs with a desktop key agent: use HTTPS
  (`gh auth setup-git`).
- On Linux, Reply's input sits between two rules, not on a fill: there's no Rex app to read a
  theme from.
