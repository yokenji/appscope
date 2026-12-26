# AppScope

A terminal monitor that shows your PC per **application**: CPU, memory, GPU, network
traffic per port, and disk use. Search any app, see what it does, and stop it.

## Install

```sh
sudo apt install clang libelf-dev   # once, for building
cargo build --release
sudo ./packaging/install.sh         # run again after an update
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
| `T` | Choose a theme: Modern dark, Colorful, Minimal |
| `Space` `?` `q` | Pause, help, quit |

The mouse works too: click rows, tabs and column titles, scroll, and pull the scrollbars.
A list that does not fit gets a scrollbar at its right side.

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
cargo build && sudo ./target/debug/appscope-probe   # checks the kernel counters
```

Without root: `appscoped --no-kernel --uid $(id -u) --socket /tmp/a.sock --db /tmp/a.db`,
then `appscope --socket /tmp/a.sock`.
