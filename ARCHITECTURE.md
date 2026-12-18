# music-cat — Architettura

Music daemon in Rust compatibile col protocollo MPD, con GUI ufficiale egui,
organizzazione della libreria alla beets e output Sonos via HTTP/UPnP.

Principio guida: si parte semplice, ma le parti che MPD ha "multiple"
(output, piattaforme) stanno dietro a un trait, così un'implementazione nuova
non tocca il resto.

## Workspace

```
crates/
  mcat-core   # libreria (SQLite), tag, scansione, import/autotag, trait Output
  mcatd       # daemon: player, coda, server protocollo MPD, server HTTP, output
  mcat        # CLI: import/organizzazione alla beets + comandi alla mpc
  mcat-gui    # egui/eframe, client MPD puro (funziona anche con il vero mpd)
deploy/       # config.toml.example, mcatd.service, mcat-gui.desktop
justfile      # dev, test, lint, fmt, install
```

4 crate solo per i tempi di compilazione: niente layer domain/application/infra.

## Interfacce

- **Protocollo MPD** su TCP (`6600`) e socket unix: è l'unica API pubblica.
  ncmpcpp, mpc, client Android e la nostra GUI parlano questo.
  Funzioni extra (import, retag) come comandi aggiuntivi, come fa MPD con `sticker`.
- **HTTP** (`6680`): serve i file della libreria (`/track/<id>`, `/cover/<id>`)
  agli output che "tirano" l'audio, cioè Sonos.

## Output

Due modelli diversi di riproduzione:

- **Locale**: il daemon decodifica (symphonia) e spinge i campioni alla scheda audio.
- **Sonos**: il daemon passa un URL e la cassa scarica e decodifica da sola.

Per questo il trait sta al livello del *brano*, non dei campioni:

```rust
pub trait Output: Send {
    fn name(&self) -> &str;
    fn play(&mut self, track: &Track) -> Result<()>;
    fn pause(&mut self) -> Result<()>;
    fn resume(&mut self) -> Result<()>;
    fn stop(&mut self) -> Result<()>;
    fn seek(&mut self, pos: Duration) -> Result<()>;
    fn status(&mut self) -> Result<OutputStatus>; // posizione, stato, brano finito
}
```

Implementazioni previste:

| Output | Come | Piattaforme |
|---|---|---|
| `LocalOutput` | symphonia + cpal | Linux (ALSA → PipeWire), macOS (CoreAudio), Windows (WASAPI) |
| `SonosOutput` | UPnP `AVTransport` (SOAP): `SetAVTransportURI` + metadati DIDL, polling `GetPositionInfo` | ovunque ci sia rete |

cpal copre già le tre piattaforme: il porting a mac/windows dell'audio è gratis.
PipeWire nativo, HTTP stream alla `httpd`, ecc. sono altre impl dello stesso trait.

Selezione output con i comandi MPD standard: `outputs`, `enableoutput`, `disableoutput`.

## Player

`mcatd` è la sorgente di verità: coda, brano corrente, stato. Gli output eseguono.
- `next`/`previous` dal client → il player chiama `play()` sull'output attivo.
- Fine brano: il player la rileva da `status()` (Sonos: polling ~1s) e avanza.
- Comandi dati dall'app Sonos vengono visti al polling successivo (ritardo ≤ 1s).

## Libreria

SQLite unico (rusqlite) sia per il database MPD che per la libreria alla beets:
una sola fonte di verità. Tag letti/scritti con lofty.

## Piattaforma

Il codice specifico di piattaforma è poco e non merita un trait:
- servizio: `mcatd service install` → systemd user (Linux); launchd/Windows service quando servono
- path: crate `directories` (config/data/cache corretti su ogni OS)
- socket unix solo con `#[cfg(unix)]`

## Stack

| Componente | Libreria |
|---|---|
| Async | tokio |
| Decodifica | symphonia |
| Audio locale | cpal |
| Tag | lofty |
| DB | rusqlite |
| HTTP | axum |
| UPnP/SOAP Sonos | reqwest + quick-xml (SSDP a mano, è un UDP multicast) |
| GUI | eframe/egui |
| Errori | thiserror (lib), anyhow (bin) |
| Log | tracing |

## Fasi

1. Workspace + justfile; `mcatd` scansiona la libreria in SQLite e parla MPD minimo
   (`status`, `currentsong`, `playlistinfo`, `add`, `play`, `pause`, `next`, `previous`, `idle`).
   Done: ncmpcpp si collega e naviga la libreria.
2. `LocalOutput`: la musica esce dalle casse del PC.
3. `SonosOutput` + server HTTP.
4. `mcat-gui` egui.
5. Import alla beets: tag MusicBrainz, rinomina con path template, copertine.

Fuori scope per ora: partitions, crossfade, replaygain, stickers, playlist salvate,
inotify (si usa `update` manuale come MPD).
