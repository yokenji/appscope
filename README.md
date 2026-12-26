# AppScope

A terminal monitor that shows your PC, or a Linux server over SSH, per **application**: CPU, memory, GPU, network
traffic per port, and disk use. Search any app, see what it does, and stop it.

## Install

```sh
sudo apt install clang libelf-dev   # once, for building
rustup target add x86_64-unknown-linux-musl   # once, for the helper for servers
./packaging/build.sh                # without sudo
sudo ./packaging/install.sh         # run both again after an update
appscope
```

`appscope --demo` shows made-up data without installing anything.
`sudo ./packaging/uninstall.sh` removes it; add `--purge` to delete the history too.

## Keys

| Key | Does |
|---|---|
| `/` | Search by name, command, user, PID or port (`:443`) |
| `↑` `↓` | Pick an app: every page and the boxes at the top then show that app |
| `Esc` | One step back: close the page, back to the whole PC, clear the search |
| `Enter` | Open the app: overview, processes, network, files, disk space |
| `o` | Open ports of the whole PC, and who can reach them |
| `f` | File tree: everything the app opens, reads and writes |
| `→` `←` | Open or close: processes of an app, branches of the process and file trees |
| `b` | Scroll the next box that has a scrollbar, with `↑` `↓`; `Esc` goes back to the list |
| `k` | Stop an app or process; always asks first |
| `s` `S` | Choose the column to sort by, for every table on screen; reverse the order |
| `t` | Live, today, 7 days, 30 days |
| `1`-`4` | On the main screen: Apps, Network, Disk, System |
| `1`-`5` `Tab` | Inside an app: choose a tab |
| `c` | Connect to a server |
| `T` | Choose a theme: Modern dark, Colorful, Minimal |
| `q` | On a server: disconnect, back to this PC. On this PC: quit |
| `Space` `?` | Pause, help |

The mouse works too: click rows, tabs and column titles, scroll, and pull the scrollbars.
A list that does not fit gets a scrollbar at its right side.

## Watching a server

Press `c` and choose a server, or start typing: that searches the list, and a name that is not
in it, such as `user@name:2222`, can be connected to directly. You can also start with `appscope --ssh web-server`. The list has the
servers used before and the names from your SSH config. `--port` and `--key` are only needed
for what is not in that config.

- **Nothing is installed.** AppScope sends one small helper program along, which deletes its own
  file as soon as it runs. It only reads, opens no port, and ends when you leave, or after a
  minute without contact.
- **Your own `ssh` makes the connection**, so keys, agent and jump hosts work as usual. When it
  has a question, such as a password, a passphrase or whether you trust a new server, AppScope
  shows it in a window (needs OpenSSH 8.4 or newer on this PC).
- **Passwords** are passed on to `ssh` or to `sudo` on the server and wiped from memory. They
  are never saved. AppScope never reads a key. It remembers the server, port, path of the key
  and the choice for sudo in `~/.config/appscope/config.toml`.
- **A lost connection** is tried again for 30 seconds, when that needs no password. After that
  you are back at this PC, and `c` and `Enter` connect again.
- **Live only:** no history, file tree, disk space per app or GPU, and nothing can be stopped.
- **As a normal user** Linux shows traffic, ports and disk use of your own processes only; the
  rest shows `?`. **With sudo** (`Tab` in the connect window, or `--sudo`) or as `root@server`
  you see the apps of all users and containers.
- Only TCP is counted, and very short connections can be missed.
- Works on Linux with an Intel or AMD processor (`x86_64`).

## How it works

- `appscoped` is a small root service. It counts traffic with eBPF, reads `/proc`, and
  saves totals once a minute in `/var/lib/appscope/history.db`: minutes for 48 hours,
  hours for 35 days.
- `appscope` is the screen and runs as you. Without the service it still works, but
  without traffic per app, history and the disk use of other users' processes.

The service only reads. It has no network listener, answers only root and the user who
installed it, and cannot stop anything. Stopping happens from the screen, with your own
rights or after your sudo password.

Command lines, remote addresses and file names are shown live but never saved.
Environment variables are not read.

## What the numbers mean

- **Network** is the data apps send and receive, without packet headers and repeats, so it is
  a little below what your router reports. The total at the top does include headers. Traffic
  of Linux itself, such as ping, belongs to no app.
- **Port** is the app's own port when it offers a service, marked `(own)`, otherwise the port
  it connects to.
- **Interface** is the one a connection uses, such as Wi-Fi, a cable or a VPN. A container shows
  its Docker network, because its traffic leaves through that. Traffic shows up after an app
  sent or received something.
- **Can be reached by** says on which addresses a port listens. A firewall can still block it.
  Ports that a container opens later can take up to a minute to appear.
- **Delay** is the time to the other end and back, and **sent again** counts lost data that was
  repeated. Only TCP measures these.
- **Work waits** is the share of the last 10 seconds in which programs had to wait for the CPU,
  memory or disk. It shows a bottleneck better than how busy something is.
- **Disk delay** is the average time a read or write took.
- **Memory** is the private memory of all processes of an app plus its largest shared part.
- **CPU** is a share of the whole PC: 100% means all cores are busy.
- **Processes** is a tree of which process started which, also when that is another app. When a
  process ends, Linux hands its children to systemd, so they then appear as started by systemd.
- **Files** is a tree of the files an app opens, reads and writes, counted from the moment you
  select it. It includes files read from memory instead of the disk. Files that were already
  open appear once they are read or written. Memory-mapped files show that they were opened,
  not how much was read; some `io_uring` use, renames and deletes are not visible.
- **Space** matches folders by name. Check them before you delete anything.
- **NVIDIA** chips are never woken up to be measured, and may report only some processes.

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace && sudo ./target/debug/appscope-probe   # checks the kernel counters
```

Without root: `appscoped --no-kernel --uid $(id -u) --socket /tmp/a.sock --db /tmp/a.db`,
then `appscope --socket /tmp/a.sock`.
