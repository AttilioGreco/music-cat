# music-cat — Architettura

Music daemon in Rust compatibile col protocollo MPD, con GUI ufficiale egui,
organizzazione della libreria alla beets e output Sonos via HTTP/UPnP.

Principio guida: si parte semplice, ma le parti che MPD ha "multiple"
(output, piattaforme) stanno dietro a un trait, così un'implementazione nuova
non tocca il resto.

## Workspace

```
crates/
  mcat-core   # libreria (SQLite), tag, scansione, import/autotag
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
- **HTTP** (`6680`, `http_bind`, tutte le interfacce): serve i file della libreria
  agli output che "tirano" l'audio, cioè Sonos. Vedi sotto.

## HTTP

`crates/mcatd/src/http.rs`, axum + `tower-http::ServeFile` (HEAD, Range e
If-Modified-Since: Sonos fa seek con Range). Ascolta su tutta la LAN perché la
cassa deve raggiungerlo, quindi l'unico controllo d'accesso è un token.

- Token: 128 bit dal CSPRNG del sistema (`getrandom`), esadecimale, generato a
  ogni avvio e tenuto solo in memoria (gli URL vengono rimandati alla cassa a
  ogni play). Confronto a tempo costante (`subtle`).
- Unica route: `GET|HEAD /{token}/track/{id}.{ext}`. Il path sul disco viene
  sempre dal database tramite l'id numerico, mai dalla richiesta. `{ext}` è
  cosmetica (Sonos riconosce il formato da lì) ma deve coincidere con quella del
  brano. Token errato, id sconosciuto, estensione diversa, altri metodi e altri
  path rispondono tutti 404, senza rivelare che la route esiste.
- Il path canonico del file deve stare sotto la radice canonica della libreria:
  un symlink che punta fuori viene rifiutato anche se la scansione lo segue.
- Il lock dello stato globale è tenuto solo per la ricerca dell'id, non durante lo streaming.
- Il token non viene mai loggato; le richieste sono a livello debug senza URI.
- Se il bind fallisce, `mcatd` logga l'errore e continua senza HTTP (MPD funziona).
- `Media::track_url(host, &track)` costruisce l'URL per la cassa; `host` è
  l'indirizzo locale raggiungibile dalla cassa, da `local_ip_towards(peer)`.

## Output

Due modelli diversi di riproduzione:

- **Locale**: il daemon decodifica (symphonia) e spinge i campioni alla scheda audio.
- **Sonos**: il daemon passa un URL e la cassa scarica e decodifica da sola.

Il trait `Output` vive in `crates/mcatd/src/output.rs` e opera a livello di brano.
`play` avvia un brano da zero e `set_next` prepara il successivo per la
riproduzione gapless. L'output gestisce pausa, ripresa, arresto, seek e volume.
`elapsed` restituisce la posizione effettiva nel brano corrente.

L'output invia gli eventi al player tramite un canale Tokio mpsc unbounded.
`Started(id)` segnala che l'output è già passato al brano preparato,
`Finished` che ha raggiunto la fine senza un successore e `Error` che il brano
corrente non è riproducibile.

`LocalOutput` è il valore predefinito. Un thread decodifica l'audio con
Symphonia, un altro possiede lo stream cpal e il callback legge da un buffer
SPSC senza blocchi. Brani con lo stesso formato condividono il buffer per la
riproduzione gapless. Il callback rileva il passaggio al primo frame del brano
successivo e conta i frame riprodotti per calcolare `elapsed`. Se cambia la
frequenza o il numero di canali, lo stream viene riaperto dopo lo svuotamento.
Per AAC in MP4, vengono usati i metadati iTunSMPB o una singola edit list
a velocità normale per rimuovere il ritardo e il padding del codec.

`NullOutput` simula la riproduzione con un timer, usando la durata del brano e
tenendo conto di pause e seek. Si può selezionare con `output = "null"`.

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
- Il player aggiorna il brano corrente e applica le opzioni della coda quando
  riceve gli eventi dell'output, poi prepara il brano successivo con `set_next`.
- Sonos rileverà i cambiamenti di riproduzione al polling successivo (~1s).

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
2. Trait `Output` e simulazione con `NullOutput`, poi riproduzione audio con `LocalOutput`.
3. `SonosOutput` + server HTTP.
4. `mcat-gui` egui.
5. Import alla beets: tag MusicBrainz, rinomina con path template, copertine.

Fuori scope per ora: partitions, crossfade, replaygain, stickers, playlist salvate,
inotify (si usa `update` manuale come MPD).
