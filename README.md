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

Press **/**, type a package name or description, and press Enter. Use the arrow keys to
highlight a result, then press **D** to clone it. Checkouts live in
`~/.local/share/aurtui/packages/` (or `$XDG_DATA_HOME/aurtui/packages/`).
Each checkout is named for its AUR package base, so split packages share
one directory. Existing checkouts are reused with local edits intact.

Press **B** to build the highlighted package after confirmation. aurtui lets
pacman handle dependencies from your configured repositories. If a missing
dependency has an exact, version-compatible AUR package, aurtui asks before
building and installing it, and resolves its dependencies first. For a virtual
dependency with no exact match, install a provider and retry. The requested
package is built with `makepkg -sri --needed`.
Press **/** to search again or **Q** to quit.

## Resume from the download cache

Press **C** to show downloaded recipes. The cache and saved lists mark
packages present in pacman's local database with **✓ INSTALLED**. Press
**B** on an uninstalled cache entry to build it from its existing checkout.

Press **R** on an installed entry to confirm uninstalling it with pacman.
After successful removal, aurtui also removes it from the saved selection.
Its downloaded recipe stays available for reinstalling or deleting.
Press **R** on an uninstalled cache entry to delete the checkout after
confirmation. Split packages share that checkout.

## Update packages installed by aurtui

Press **U** to check the original AUR Git repositories for new commits.
Highlight an update and press **B** to confirm the build and installation.
For split packages, the update installs the highlighted package only.

Eligibility comes from successful installs of clean AUR checkouts recorded by
this version of aurtui. The record is local to the machine. Existing selection
files and imports carry no install history. Packages removed or replaced
outside aurtui are excluded, and the update workflow leaves your recipe repo
and existing checkouts alone.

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
