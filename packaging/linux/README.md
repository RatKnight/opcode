# opcode on Linux (RatKnight fork)

`opcode-update.sh` builds the `rat` branch of RatKnight/opcode and installs it
for the current user. `opcode-update.timer` runs it every hour, so pushing to
`rat` updates the app. Upstream (winfunc/opcode) changes only arrive when they
are merged into `rat`.

Build needs:
- `bun` on the host (Homebrew).
- A distrobox called `opcode-build` (Fedora toolbox matching the host release)
  with: `webkit2gtk4.1-devel gtk3-devel libappindicator-gtk3-devel
  librsvg2-devel openssl-devel libsoup3-devel javascriptcoregtk4.1-devel
  sqlite-devel libzstd-devel gcc gcc-c++ make pkgconf-pkg-config rust cargo`.

The binary links the system webkit2gtk, OpenSSL, SQLite and libzstd, so OS
updates patch those libraries.

`opcode-upstream-check.timer` runs weekly and only notifies you when the
original project has commits this fork doesn't.

Install:

    install -Dm755 packaging/linux/opcode-update.sh ~/.local/bin/opcode-update.sh
    install -Dm644 packaging/linux/opcode-update.{service,timer} -t ~/.config/systemd/user/
    ~/.local/bin/opcode-update.sh --force
    systemctl --user enable --now opcode-update.timer
    install -Dm644 packaging/linux/opcode-upstream-check.{service,timer} -t ~/.config/systemd/user/
    systemctl --user daemon-reload && systemctl --user enable --now opcode-upstream-check.timer

Installed files: `~/.local/bin/opcode`, `~/.local/share/applications/opcode-rat.desktop`,
`~/.local/share/icons/hicolor/128x128/apps/opcode-rat.png`. State and log:
`~/.local/share/opcode-rat/` (`update.log`, `installed-commit`, build clone in `src/`).

Uninstall:

    systemctl --user disable --now opcode-update.timer opcode-upstream-check.timer
    rm ~/.config/systemd/user/opcode-upstream-check.{service,timer} ~/.local/bin/opcode-upstream-check.sh
    rm ~/.config/systemd/user/opcode-update.{service,timer} ~/.local/bin/opcode{,-update.sh} \
       ~/.local/share/applications/opcode-rat.desktop ~/.local/share/icons/hicolor/128x128/apps/opcode-rat.png
    rm -r ~/.local/share/opcode-rat
