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
  mcat        # CLI: ricerca e gestione dei doppioni tramite il daemon MPD
  mcat-gui    # egui/eframe, client MPD puro (funziona anche con il vero mpd)
deploy/       # config.toml.example, mcatd.service, mcat-gui.desktop
justfile      # dev, gui, test, lint, fmt, install
```

4 crate solo per i tempi di compilazione: niente layer domain/application/infra.

## Interfacce

- **Protocollo MPD** su TCP (`6600`) e socket unix: è l'unica API pubblica.
  ncmpcpp, mpc, client Android e la nostra GUI parlano questo.
  Funzioni extra (import, retag) come comandi aggiuntivi, come fa MPD con `sticker`.
  Le playlist salvate sono file M3U in `playlist_dir` (predefinita
  `<data_dir>/playlists`). Si può riusare la directory di MPD. I comandi per
  consultarle, modificarle e caricarle usano la sintassi MPD, con notifiche
  `idle stored_playlist` per le modifiche e `idle playlist` per il caricamento.
  `albumart` cerca prima i nomi convenzionali nella directory del brano. Per le
  directory di un solo album prova anche le immagini con «front» o «cover» nel nome,
  l'unica immagine idonea e le sottocartelle immediate di scansioni, dando precedenza
  alla copertina incorporata che si legge con `readpicture`. La ricerca estesa
  esclude la radice della libreria. Entrambi trasferiscono i dati a blocchi binari
  con offset e limite per connessione (`binarylimit`, predefinito 8192 byte).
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
corrente non è riproducibile. `Paused`, `Resumed` e `Stopped` segnalano
cambiamenti rilevati sulla cassa Sonos, per esempio dall'app Sonos. Il player
aggiorna lo stato e notifica il sottosistema MPD `player`.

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

All'avvio l'output locale ha ID 0 ed è attivo. Con il server HTTP disponibile,
ogni cassa Sonos configurata in `sonos` o trovata via SSDP ha un output con il
nome della stanza. La discovery dura circa due secondi e un errore lascia
disponibile l'output locale.

I comandi MPD `outputs`, `enableoutput`, `disableoutput` e `toggleoutput`
gestiscono la selezione. Una sola uscita può essere attiva alla volta. Se si
cambia uscita durante la riproduzione, il player ferma quella precedente e
avvia il brano corrente dalla posizione raggiunta. Disabilitare l'unica
uscita attiva ferma la riproduzione. Un cambio di uscita notifica `output`.

`SonosOutput` accoda le richieste SOAP a un task Tokio. La cassa scarica
l'URL HTTP del brano e riceve i metadati DIDL-Lite. Il task prepara il
successivo con `SetNextAVTransportURI` per il gapless. Se la cassa rifiuta il
comando, il task avvia il successivo quando rileva la fine del brano. Il
polling di posizione e stato avviene ogni secondo durante la riproduzione
e la pausa. `elapsed` interpola l'ultima posizione quando il brano è in
riproduzione. Se un'altra sorgente prende il controllo, il task segnala
l'arresto e interrompe il polling. Lo spegnimento del daemon termina il task
senza inviare `Stop`.

Con la discovery automatica, `mcatd` ripete la ricerca SSDP dopo circa cinque
secondi dall'avvio e poi ogni minuto. Il comando MPD `mcat_discover` attende la
ricerca in corso oppure ne avvia una subito. Con `sonos` esplicito, solo il
comando riprova gli indirizzi configurati dopo l'avvio. Ogni nuovo IP ottiene
un nuovo ID e genera una notifica `output`. Le casse assenti conservano il loro
ID e un cambio di IP produce una nuova voce.

`mcat_dupes_scan` avvia in background una ricerca di copie identiche tra i
brani della libreria, in sola lettura. `mcat_dupes` mostra stato, avanzamento e
gruppi trovati, `mcat_dupes_songs` elenca le copie di un gruppo e
`mcat_dupes_trash SCAN GROUP KEEP` ricontrolla i file del gruppo, aggiorna
playlist e coda, sposta le copie nel cestino del desktop e avvia una scansione
incrementale. `mcat_dupes_trash_all SCAN GROUP:KEEP ...` convalida tutte le
coppie prima di spostare i file. Elabora i gruppi in sequenza, preserva i brani
da tenere in ciascun gruppo e usa un solo avanzamento, resoconto e scansione
incrementale per l'intero lotto. Il lettore MPD accetta righe di lunghezza
dinamica e il comando non impone un limite al numero di coppie.
`mcat_dupes_cancel` richiede l'annullamento tra un file e l'altro. Dopo lo spostamento,
`mcat_dupes` riporta il conteggio delle copie spostate e i file saltati con la
relativa causa. I risultati e gli indici dei gruppi restano in memoria fino
alla ricerca successiva. I cambi di stato sono visibili ai client che indicano
esplicitamente `mcat_dupes` in `idle`. Poiché la porta MPD
non ha autenticazione, `mcat_dupes_trash` e `mcat_dupes_trash_all` sono accettati
solo da client sulla stessa macchina (indirizzo loopback o uguale a quello
locale della connessione). Agli altri il daemon
risponde `permission denied` e non compare in `commands`. Il daemon chiude inoltre
la connessione davanti a una richiesta HTTP, per evitare che una pagina web nel
browser dell'utente invii comandi MPD nel corpo di un POST.

`mcat_tag_search` fissa i brani selezionati dalla libreria e cerca in
background le edizioni su MusicBrainz, in sola lettura. `mcat_tag` mostra
l'avanzamento e le proposte raggruppate per album, `mcat_tag_tracks` mostra i
tag attuali e proposti, e `mcat_tag_cancel` annulla la ricerca indicata. I
comandi sono riservati ai client locali e gli aggiornamenti arrivano con
`idle mcat_tag`. La ricerca successiva sostituisce le proposte in memoria.

## Player

`mcatd` è la sorgente di verità: coda, brano corrente, stato. Gli output eseguono.
- `next`/`previous` dal client → il player chiama `play()` sull'output attivo.
- Il player aggiorna il brano corrente e applica le opzioni della coda quando
  riceve gli eventi dell'output, poi prepara il brano successivo con `set_next`.
- Sonos rileverà i cambiamenti di riproduzione al polling successivo (~1s).

## GUI

`mcat-gui` usa solo il protocollo MPD su TCP. Legge `MPD_HOST` e `MPD_PORT`
(valori predefiniti `127.0.0.1` e `6600`). Due thread standard possiedono due
connessioni indipendenti. Il primo esegue i comandi e invia i risultati alla UI
tramite canali, chiedendo a egui un repaint. Il secondo resta in `idle` e
segnala al primo i sottosistemi cambiati. `player`, `mixer` e `options`
aggiornano `status` e `currentsong`, `stored_playlist` aggiorna `listplaylists`
e `output` aggiorna anche `outputs`. La notifica `playlist` servirà al pannello
della coda. Entrambe le connessioni si riconnettono con backoff. Durante la
riproduzione egui interpola il tempo dall'ultimo `status` e ridisegna la barra
ogni 250 ms senza interrogare il server.

`theme.rs` centralizza palette, stili e font. La UI usa le icone Phosphor
Regular e incorpora Inter quando `Inter-Regular.ttf`, `Inter-SemiBold.ttf` e
`Inter-Bold.ttf` sono presenti in `crates/mcat-gui/assets/fonts/`, accanto alla
licenza OFL. In assenza dei file usa il font predefinito di egui. L'enum `View`
gestisce la navigazione fra le pagine.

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
| UPnP/SOAP Sonos | Hyper + quick-xml (SSDP via UDP multicast) |
| GUI | eframe/egui, egui-phosphor |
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

`mcatd` osserva ricorsivamente la directory musicale con `notify` (inotify su Linux)
e avvia scansioni incrementali dopo 5 s di quiete, al massimo una ogni 30 s.
Il comando MPD `update` rimane disponibile.

Fuori scope per ora: partitions, crossfade, replaygain, stickers.
