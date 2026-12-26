# AppScope

A terminal monitor for Linux that shows what each **app** is doing, instead of each process:
CPU, memory, GPU, disk, and network traffic per port. It can also watch a Linux server over
SSH, without installing anything there.

```
  AppScope
  1 Apps  2 Network  3 Disk  4 System  5 Servers      Live  Today  7d  30d
╭ CPU 61.1% ─────╮ ╭ Memory 34G/62G ╮ ╭ Network 2.1M/s ╮ ╭ Disk 11.2M/s ───╮
│ ⣿⣿⣿⣷⣤⡀         │ │ ⣿⣿⣿⣿⣿⣿⣿⣇⣀⣀⣀⣀⣀⣀ │ │ ↓ 1.9M  ⣿⣿⣿⣿⣶⣶ │ │ R 977K  ⣿⣿⣿⣿⣿⣿⣿ │
│ ⣿⣿⣿⣿⣿⣿⣦⣄   ⢀⣠⣶ │ │ swap ⣇⣀⣀  2.0G │ │         ⣿⣿⣿⣿⣿⣿ │ │         ⣿⣿⣿⣿⣿⣿⣿ │
│ ⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿ │ │ gpu  ⣇⣀⣀ 12.0% │ │ ↑ 137K  ⣿⣿⣿⣿⣿⣿ │ │ W 10.2M ⣀⣀⣀⣀⣠⣶⣿ │
╰────────────────╯ ╰────────────────╯ ╰────────────────╯ ╰─────────────────╯
╭ Apps 6 ──────────────────────────────────────────────────────────────────╮
│ APP                                        CPU▾      MEM       ↓       ↑ │
│ llama-server                    ⣿⣿⣿⣿⣀⣀⣀⣀  51.8%     6.0G       ·       · │
│ Google Chrome                   ⣇⣀⣀⣀⣀⣀⣀⣀   4.3%     4.1G    1.8M    117K │
│ Slack                           ⣇⣀⣀⣀⣀⣀⣀⣀   3.6%     1.2G       ·       · │
│ shop-postgres-1 docker          ⣇⣀⣀⣀⣀⣀⣀⣀   1.2%     210M    3.9K    8.8K │
│ Linux kernel                    ⣇⣀⣀⣀⣀⣀⣀⣀   0.2%       0B       ·       · │
│ systemd-resolved service        ⣇⣀⣀⣀⣀⣀⣀⣀   0.1%    24.0M    700B    900B │
╰──────────────────────────────────────────────────────────────────────────╯
  / search  Enter details  k stop  s sort  ? help  c connect  q quit
```

The example shows made-up data.

## What you need

- Linux with systemd, on an Intel or AMD processor
- A kernel with BTF, which most current distributions have. This file must exist:
  `/sys/kernel/btf/vmlinux`
- Rust 1.89 or newer with `rustup`, to build it. The steps below install it.

AppScope is made and used on Ubuntu 26.04. Other distributions may work, but are not tested.

## Install

```sh
# Ubuntu: the tools to build it
# (leave out rustup if you already have it from rustup.rs)
sudo apt install git build-essential pkg-config clang libelf-dev rustup
rustup default stable
rustup target add x86_64-unknown-linux-musl

# Download and build, without sudo
git clone https://github.com/yokenji/appscope.git
cd appscope
./packaging/build.sh

# Install, with sudo from your own account
sudo ./packaging/install.sh
```

Then start it with `appscope`.

To look around first, run `./target/release/appscope --demo` after building. It shows made-up
data and installs nothing.

**Update:** in the `appscope` folder, run `git pull`, `./packaging/build.sh` and
`sudo ./packaging/install.sh`.

**Remove:** run `sudo ./packaging/uninstall.sh`. Add `--purge` to delete the saved history too.
Your settings stay in `~/.config/appscope`, and `~/.local/state/appscope` when you had alerts about
servers.

## First steps

1. The list shows your apps, the busiest first. Press `s` to sort by another column.
2. Choose an app with `↑` and `↓`. The boxes at the top then show only that app. `Esc` goes back
   to the whole PC.
3. Press `Enter` to open the app: its processes, network, files and disk space.
4. Press `2` for the network traffic per app and port, `3` for disks, `4` for the whole system.
5. Press `/` to search, for example for a name, or for a port with `:443`.
6. Press `k` to stop or restart an app, service or container. It always asks first. For system
   services and apps of other users, `sudo` asks for your password. An app from your menu is
   closed and opened again, but never by force. Terminals and other programs can only be stopped.

Press `?` for all keys and `q` to quit.

## Watch a server

Press `c` and choose a server. The list has the names from your SSH config and the servers you
used before. For a new one, type its address, such as `user@server` or `user@server:2222`.
Press `q` to go back to your own PC.

You can also start with it:

```sh
appscope --ssh user@server          # your own apps on the server
appscope --ssh user@server --sudo   # the apps of all users
appscope --ssh user@server --sudo --udp   # and their UDP traffic and files
```

- **sudo:** without it, Linux only shows traffic, ports and disk use of your own apps. The
  rest shows `?`. In the connect window, `Tab` turns sudo on. With sudo, the helper
  below runs as root on the server.
- **UDP and files:** press `Tab` once more to also count UDP, such as DNS and HTTP/3, and to see
  which files an app uses (`f`). This needs sudo and Linux 5.5 or newer with BTF. Small programs
  then count in the kernel of the server while you watch, and Linux removes them when you leave.
  Files are only followed for the app you look at, at most the 500 busiest.
- **Login:** AppScope uses the `ssh` on your PC, version 8.4 or newer, with your own keys and
  settings. Questions, such as a password, appear in a window. Passwords are not saved.
- **On the server:** a small helper program runs while you watch. It deletes its own file when
  it starts, and stops when you leave. It changes nothing, unless you stop or restart something.
- **Lost connection:** AppScope tries again for 30 seconds, but only if no password is needed.
  Otherwise you go back to your own PC.

### Stop or restart something on a server

Select a service or container and press `k`. The window shows the name of the server and asks
first, with Restart already chosen.

- **System services** need sudo. **Containers** need sudo, or a user who may use Docker.
- After a stop, AppScope cannot start it again. Use Restart, or start it on the server yourself.
- SSH, the network, VPNs and logins cannot be stopped or restarted, because you could lose the
  way into the server.
- Other programs on a server cannot be stopped.
- If something stops again right after a restart, AppScope says so. Its logs are on tab `6`.

### Several servers at once

Press `5` to see your servers below each other, each with its CPU, memory, fullest disk, traffic
and busiest app. A `!` marks what is above 90%.

- `+` adds a server and `-` takes it off. AppScope remembers which ones are on the page.
- `Enter` opens a server with all its details, and `q` goes back to the page.
- Servers with an SSH key connect by themselves. The others say what they need, such as a
  password. Press `Enter` there to give it. The connection then stays until you quit AppScope.
- A server that cannot be reached is tried again after 5, 10, 30 and then every 60 seconds.

The numbers are renewed every 5 seconds, and only while AppScope is open. For notifications, see
[Alerts about your servers](#alerts-about-your-servers).

On a server there is no history, disk space per app or GPU. Very short TCP
connections can be missed. The server needs an Intel or AMD processor.

## Keys

| Key | Does |
|---|---|
| `/` | Search by name, command, user, PID or port (`:443`) |
| `↑` `↓` | Pick an app: every page and the boxes at the top then show that app |
| `Esc` | One step back: close the page, back to the whole PC, clear the search |
| `Enter` | Open the app: overview, processes, network, files, disk space, logs |
| `o` | Open ports of the whole PC, and who can reach them |
| `u` | What fills the disk, folder by folder |
| `f` | Files the app opens, reads and writes, as a tree |
| `n` | Connections: show names, such as `github.com`, or IP addresses |
| `l` | Logs of the app, see below |
| `→` `←` | Open or close: processes of an app, branches of the process and file trees |
| `b` | Scroll the next box that has a scrollbar, with `↑` `↓`; `Esc` goes back to the list |
| `k` | Stop or restart an app, service or container; always asks first |
| `s` `S` | Choose the column to sort by, for every table on screen; reverse the order |
| `t` | Live, today, 7 days, 30 days |
| `1`-`5` | On the main screen: Apps, Network, Disk, System, Servers |
| `+` `-` | On the page Servers: add a server, or take it off |
| `1`-`6` `Tab` | Inside an app: choose a tab |
| `c` | Connect to a server |
| `a` | Alerts, see below |
| `T` | Choose a theme: Modern dark, Colorful, Minimal |
| `q` | On a server: back to this PC or to the page Servers. On this PC: quit |
| `Space` `?` | Pause, help |

The mouse works too: click rows, tabs and column titles, scroll, and pull the scrollbars.
A list that does not fit gets a scrollbar at its right side.

## What fills the disk

Press `u` to see your disks. Choose one and press `Enter`. AppScope then reads all folders, and that
can take a minute on a large disk. You can do something else in AppScope in the meantime.

- `→` and `←` open and close a folder. The largest is on top.
- `f` shows the 500 largest files of the disks you opened, and `f` again goes back to the folders.
- `r` reads the disk again, for example after you deleted something.
- The line at the top shows the full path of the selected folder or file.
- **Docker** shows its images, volumes, containers and build cache, as Docker itself tells it.
- **Not visible to you** is space in folders that need admin rights. Open that line to see which.

AppScope only looks here: it can't delete or change anything on this page.

It works for a server too: connect to it and press `u`. The server reads its own folders and sends
only the largest to your PC. Connect with sudo to see the folders that are closed to your own user.
Names of folders and files are only shown, never saved.

## Logs

Press `l` on an app to see its last 1,000 messages and follow new ones, on your PC and on a
server. AppScope finds the log by itself:

- **Service:** the Linux journal, and the log files it has open, such as `access.log` of nginx
- **Docker container:** the log that Docker keeps
- **Other apps:** the log files they have open, and the Linux journal

In the log, `↑` stops at the lines you are reading and `End` goes back to the newest. `/` shows
only the lines with your words, and `←` `→` goes to the other logs of the app. Errors are red
with an `E`, warnings amber with a `W`. AppScope guesses this from the text, so it can miss some.

- Some apps have no log. What a program writes only to a terminal cannot be read afterwards.
- You only see what your user may read. On your PC that takes the groups `adm` and `docker`;
  on a server, connect with sudo.
- Logs can contain private data. AppScope shows them and saves nothing.

## Alerts

AppScope can show a notification on your desktop when something needs attention, also when it is
closed. This is off at first. Press `a` and then `Enter` to turn it on.

| Alert | Normal limit |
|---|---|
| An app uses a lot of CPU | 50% of the PC, on average for 5 minutes |
| An app uses a lot of memory | 50% of the memory of the PC |
| An app uses a lot of internet | 20 GB in one day |
| The memory is almost full | 90% |
| A disk is almost full | 90% |

In the same window, `←` `→` changes a limit or turns it off, and you can send a test. Select an app
first to turn off alerts about that app only.

- You get one notification per problem, and at most one an hour for the same problem.
- They need the AppScope service and a desktop with notifications, such as KDE or GNOME.

### Alerts about your servers

Choose `Also watch my servers` in the same window. It watches the servers on page `5`.

| Alert | Normal limit |
|---|---|
| A server cannot be reached | for 5 minutes |
| A server is very busy | 90% CPU, on average for 5 minutes |
| A server's memory is almost full | 90% |
| A server's disk is almost full | 90% |

- **Your PC does the watching**, so it must be on and you must be logged in. While it sleeps or is
  offline, you get no alerts.
- **It cannot ask you anything**, so it needs an SSH key without a password, or one that your SSH
  agent has already unlocked. The window shows which servers it cannot log in to. It tries those
  again once an hour.
- **It logs in as a normal user**, never with sudo, and looks every 30 seconds. The server needs
  nothing installed. It works like watching a server on the screen.
- **On the road:** a server only counts as down on a network where it was reached before. So you
  get no alert when your home server cannot be reached from a train.
- When all servers are gone at once, you get one alert, because then it may be your own internet.

## Good to know about the numbers

- **CPU** is a share of the whole PC: 100% means that all cores are busy.
- **Network** is what apps send and receive, without the extra data that networks add. It is a
  little lower than what your router shows. Ping, WireGuard and other traffic of Linux itself
  belongs to no app.
- **Port** is the app's own port when it offers a service, marked `(own)`. Otherwise it is the
  port it connects to.
- **Interface** is the network an app uses, such as Wi-Fi or a VPN. A container shows its Docker
  network.
- **Names of connections:** press `n` to switch between IP addresses and names. AppScope remembers
  your choice. It shows the name that an app recently looked up. If that is not known, it asks your
  DNS server, and that can give the name of a machine at a hosting company. `+1` means that one
  more name belongs to that address. If there is no name, you see the address.
- **Can be reached by** shows where a port listens. A firewall can still block it.
- **Work waits** shows how long programs had to wait for the CPU, memory or disk. A high number
  means that this part slows the PC down.
- **Files** counts from the moment you select the app. Files read from memory count too, so it
  can be more than the real disk traffic. For services and containers, programs that run very
  short are included. Some kinds of file use are not visible, such as files that an app maps into
  its memory.
- **Space** finds folders by their name, so it can be wrong. Check before you delete anything.
- **GPU:** only Intel and NVIDIA. NVIDIA chips are not woken up to be measured, and may report
  only some processes.

## How it works and what it saves

AppScope has two parts:

- `appscope` is the screen. It runs as you.
- `appscoped` is a small service that runs as root, because Linux hides much of this
  information from normal users. It counts the traffic in the kernel with eBPF. It only reads,
  cannot stop anything and is not reachable over the network. It answers only root and the
  user who installed it. That user can then see the apps, commands and file names of all
  users of this PC.

On a server, the helper can stop or restart a service or container, but only when you choose that.

With alerts on, `appscope --alerts` also runs in the background, as you and not as root. It is
a systemd user service, `appscope-alerts`, and looks at the last measurement every 10 seconds. When
you also watch servers, it keeps an SSH connection to each of them.

Without the service, AppScope still works, but without traffic per app, file list, history and
alerts.

The service saves the totals per app and port in `/var/lib/appscope/history.db`: per minute for
48 hours and per hour for 35 days. Commands, addresses and their names, file names and logs are
shown but not saved.

AppScope sends nothing to the internet, except over SSH to a server you choose, and questions to
your DNS server when you show names of connections (`n`). The servers you
used (address, port, path of the key, sudo or not), your theme and the limits for alerts are saved
in `~/.config/appscope/config.toml`. The last alerts are kept in memory until you log out. With
alerts about servers, `~/.local/state/appscope/servers.json` remembers on which networks each server
was reached, as numbers that do not show which network it is.

## Problems

- **"Limited data" at the top:** the screen cannot use the service, and the text after it says why.
  If it is not running, look at `systemctl status appscoped` and `journalctl -u appscoped`.
- **The build stops:** check that all packages above are installed and that `rustc --version`
  shows 1.89 or newer.
- **No alerts:** press `a` and send a test. If nothing appears, look at
  `journalctl --user -u appscope-alerts`, and check that "do not disturb" is off.
- **The counts look wrong:** this checks them against known traffic and files:
  `cargo build --workspace && sudo ./target/debug/appscope-probe`

## For developers

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## License

[MIT](LICENSE). You may use, change and share it, also commercially, as long as you keep the
copyright notice. There is no warranty.

Everything in `crates/daemon/bpf` has the [GPL-2.0](crates/daemon/bpf/LICENSE) license instead:
two small programs that run inside the kernel, and `vmlinux.h`, which is made from the kernel.
They use kernel functions that Linux only allows for programs with a GPL-compatible license.
They are also part of the built `appscoped` and `appscope-helper`, so if you share those files,
the GPL applies to that part.
