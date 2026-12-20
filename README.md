# music-cat

A music player for the files you own, for Linux. Site: <https://music-cat.crazylinux.it>

![The music-cat window](docs-site/src/assets/albums.png)

- A background service (`mcatd`) owns the library, the queue and the sound.
- It speaks the MPD protocol, so clients like ncmpcpp and mpc work with it.
- It plays on the local sound card or on Sonos rooms found on the network.
- `mcat-gui` is the native window. It also works with a real MPD server.
- Identical copies and extra editions of an album can be found and moved to the trash, from the window or with `mcat dupes`.

It is an early version.

## Install

You need a recent stable Rust, a C compiler, the ALSA development files, [just](https://just.systems) and the fish shell.

```sh
just install
```

This installs the programs in `~/.local/bin` and starts `mcatd` as a user service. Settings are in
`~/.config/music-cat/config.toml`; every option is in [config.toml.example](deploy/config.toml.example).
The default port is 6600, the same as MPD.

Run `mcat status` to see which daemon is running, its build and executable path, and the library size.

The MPD port has no password. By default it only accepts connections from your own computer.

## Development

`just` lists the commands; `just test` and `just lint` run the checks. The design is in
[ARCHITECTURE.md](ARCHITECTURE.md) (in Italian).

## License

[MIT](LICENSE). Code and fonts from other projects are listed in [THIRD_PARTY.md](THIRD_PARTY.md).
