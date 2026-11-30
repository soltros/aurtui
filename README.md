# aurtui

A terminal interface for the Arch User Repository. Search for a package, clone
its Git repository, and build it with makepkg when you're ready.

## Run

On Arch Linux, install the prerequisites and run from this checkout.

```sh
sudo pacman -S --needed base-devel git curl rust
cargo run --release
```

Run aurtui as your normal user. During a build, pacman can prompt for
privilege escalation and confirmation in the terminal.

## Search and install

Type a package name or description and press Enter. Use the arrow keys to
highlight a result, then press **D** to clone it. Checkouts live in
`~/.local/share/aurtui/packages/` (or `$XDG_DATA_HOME/aurtui/packages/`).
Each checkout is named for its AUR package base, so split packages share
one directory. Existing checkouts are reused with local edits intact.

Press **B** to build the highlighted package after confirmation. aurtui runs
`makepkg -sri --needed` in the checkout. Install AUR-only dependencies separately.
Press **/** to search again or **Q** to quit.

## Restore a selection

aurtui records packages in `~/.config/aurtui/package_selection.json`.
Press **S** to see the saved list or **E** to export it. On another machine,
press **I** and enter the exported JSON path. Import merges the list,
clones the repositories, and checks pacman's local database. It then asks
whether to build the missing packages.

## Back up a PKGBUILD

Press **P** to copy the highlighted checkout's PKGBUILD into
`~/aur_pkgbuilds/<package-base>/PKGBUILD`. Press **L** to do the same for
a local recipe by entering its path and choosing the destination directory
name. The destination must be an existing Git checkout. Stage and commit
the exported file there with any patches or other files the recipe needs.

## License

[GNU General Public License v3.0](LICENSE).
