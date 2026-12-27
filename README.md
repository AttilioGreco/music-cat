<p align="center"><img src="crates/mcat-gui/icons/icon.svg" alt="The music-cat logo" width="160"></p>

# music-cat

A music player for the files you own, for Linux, Windows and Mac. Site: <https://music-cat.crazylinux.it>

![The music-cat window](docs-site/src/assets/albums.png)

- A background service (`mcatd`) owns the library, the queue and the sound.
- It speaks the MPD protocol, so clients like ncmpcpp and mpc work with it.
- It plays on the local sound card or on Sonos rooms found on the network.
- `mcat-gui` is the native window. It also works with a real MPD server.
- Identical copies and extra editions of an album can be found and moved to the trash, from the window or with `mcat dupes`.
- After a duplicate search finishes, `mcat dupes --trash-all [--keep K]` moves extra copies from every group to the desktop trash without prompting. It keeps root 1 in every group by default.
- The tags of FLAC, MP3 and M4A albums can be corrected from MusicBrainz, from the "Fix tags" page or with `mcat tag`. Nothing is written before a preview and your confirmation, and every change can be undone.
- `mcat tag --all` queues every album for tag fixing in the background, `mcat tag --queue DIR...` only those in some folders. Albums already fixed are skipped unless you add `--force`. `mcat jobs` shows the progress, lists the jobs that need review or failed, and stops or resumes a batch or retries a job. `mcat tag --undo-batch ID` shows how many albums and songs a finished or stopped batch changed, asks, and puts the earlier tags back, keeping songs you changed since and listing them.

It is an early version.

## Install

Packages are on the [releases page](https://github.com/AttilioGreco/music-cat/releases/latest).
The [installation guide](https://music-cat.crazylinux.it/install/) has every step, including updates and removal.

- **Windows**: run `music-cat-windows-x86_64-setup.exe`. The program is not signed, so SmartScreen may stop it:
  choose "More info", then "Run anyway".
- **Mac with Apple Silicon**: open `music-cat-macos-arm64.dmg` and drag music-cat to Applications, then open it from
  there. The app is not notarized by Apple, so the first launch is blocked: go to System Settings, Privacy & Security,
  and choose "Open Anyway".
- **Debian and Ubuntu**: `sudo apt install ./music-cat-linux-x86_64.deb` (or `aarch64`).
- **Other Linux**, for your user only:

  ```sh
  curl -fsSL https://github.com/AttilioGreco/music-cat/releases/latest/download/install.sh | sh
  ```

- **NixOS**, or Nix on any Linux: the repository is a flake. The programs from the other packages do not start on
  NixOS.

  ```sh
  nix run github:AttilioGreco/music-cat            # try it
  nix profile install github:AttilioGreco/music-cat
  ```

  Or add the flake as an input of your configuration and use one of its modules. With home-manager, which also
  writes the settings file:

  ```nix
  imports = [ music-cat.homeModules.default ];
  services.music-cat = {
    enable = true;
    settings.music_dir = "~/Music";
  };
  ```

  With NixOS, for every user (the settings stay in each user's own file):

  ```nix
  imports = [ music-cat.nixosModules.default ];
  programs.music-cat.enable = true;
  ```

  The window then uses the service from your configuration and does not write one of its own.

Open music-cat: the first time, it sets up the background service, which then starts at login. It plays what is in your
Music folder. To use another folder, set `music_dir` in the settings file and restart the service with
`mcatd service stop` and `mcatd service start`. The About box shows where the settings file goes; it may not exist yet.
Every option is in [config.toml.example](deploy/config.toml.example).

Album lookup uses MusicBrainz by default. You can set `backend = "musicbrainz"` in the `[metadata]`
section. The `[musicbrainz]` section accepts `url` for a mirror and `contact` for the HTTP User-Agent.

The default port is 6600, the same as MPD. If an MPD server is already running there, the window uses that one.

Run `mcat status`, or open the About box, to see which daemon is running, its build and where it is installed.

### From source

You need a recent stable Rust, a C compiler, the ALSA development files, [just](https://just.systems) and the fish shell.
On Linux, `just install` puts the programs in `~/.local/bin` and starts `mcatd` as a user service.

The MPD port has no password. By default it only accepts connections from your own computer.

## Development

`just` lists the commands; `just test` and `just lint` run the checks. The design is in
[ARCHITECTURE.md](ARCHITECTURE.md) (in Italian).

## License

[MIT](LICENSE). Code and fonts from other projects are listed in [THIRD_PARTY.md](THIRD_PARTY.md).
