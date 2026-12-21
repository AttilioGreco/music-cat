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

### Coda dei tag

All’avvio il daemon ripristina il giornale delle modifiche, risolve i lavori
rimasti in esecuzione e aggiorna le righe della libreria invalidate dal
giornale. Se il ripristino fallisce, il lavoratore avvisa nel log e riprova
ogni 30 secondi prima di prendere lavori. Un solo lavoratore prende gli album
dei lotti attivi nell’ordine della coda e dorme in attesa di una notifica
quando non può procedere. Seleziona i brani per cartella, incluse le
sottocartelle dei dischi, titolo dell’album e artista.

La coda usa la ricerca di «Fix tags» senza condividere il suo stato di
avanzamento. La ricerca interattiva ha la precedenza all’avvio di un album e
all’ammissione del risultato. La coda calcola le distanze senza gli ID
MusicBrainz presenti nei file. Per scrivere richiede una proposta `strong`,
uno scarto sufficiente dal secondo gruppo e un abbinamento completo con
distanza inferiore a `0,20` per ogni coppia. Scrive solo i valori condivisi
dalle edizioni complete del miglior gruppo entro la soglia di ambiguità.
Non scrive gli ID dell’edizione e delle sue tracce, perché un’edizione
identica può non essere tra i risultati scaricati. Un titolo cambia solo
nelle maiuscole o nella punteggiatura, altrimenti restano titolo e ID del
brano già presenti. Un titolo senza lettere né cifre manda
l’album in `review`. Se la cartella della musica manca, la coda aspetta.
Verifica la chiave dell’album dai tag su disco e controlla la presenza di
file audio fuori indice nelle cartelle dell’album. Prima di scrivere o
concludere in `unchanged` ricontrolla le cartelle, l’elenco dei brani in
libreria e i file letti durante la ricerca.

La scrittura usa il giornale associato al lotto e salta i brani in uso. Dopo
la scrittura rilegge solo i file sostituiti secondo il giornale, aggiorna le
righe esistenti e notifica i client con `database`. Il costo dipende dai file
scritti nell’album. Le scansioni richieste dal client o dal monitor del
filesystem continuano a seguire il percorso normale, che visita tutta la
libreria anche quando i tag di molti file sono già aggiornati.

L’ammissione della coda prende i lock nell’ordine controllo della coda,
ricerca interattiva, duplicati, edizioni, stato del daemon. La scrittura usa
i lock della riproduzione nell’ordine transizioni e stato, dopo aver preparato
il file. Le ricerche, le attese e il calcolo degli hash non trattengono i lock
del daemon. Se il servizio è occupato o irraggiungibile il lavoro torna in
coda con una pausa di cinque minuti prima della prossima presa. Fermare un
lotto annulla la ricerca o l’attesa e rimette il lavoro in coda. Una scrittura
già iniziata termina normalmente. Se il processo si chiude mentre il
giornale è aperto, il ripristino riprende al prossimo avvio.

I comandi MPD della coda sono riservati ai client locali e usano
`idle mcat_tag` per notificare le transizioni.

- `mcat_tag_queue <directory> <artist> <album> [...]` accoda gli album indicati.
  `mcat_tag_queue_all` accoda gli album della libreria,
  `mcat_tag_queue_folders <directory> [...]` quelli dentro le cartelle indicate. La risposta contiene
  `batch` e `queued`, il numero di lavori aggiunti. Se non viene aggiunto
  alcun lavoro, il daemon risponde con un `ACK`.
- `mcat_tag_jobs` restituisce `waiting` (0 o 1) e, durante la pausa per il
  servizio di ricerca, `wait_seconds` arrotondato per eccesso. Seguono i lotti
  dal più recente, con `batch`, `status`, `label` e il conteggio per ciascuno stato
  dei lavori. Se un album è in esecuzione, il lotto include
  `current_directory`, `current_artist` e `current_album`.
- `mcat_tag_jobs <batch> <status> [offset]` restituisce fino a 100 lavori
  dello stato richiesto, in ordine di accodamento. Ogni lavoro include
  `job`, `directory`, `artist`, `album` e, se disponibili, `reason` e
  `operation`. L'offset parte da zero.
- `mcat_tag_jobs_stop <batch>` ferma il lotto, `mcat_tag_jobs_resume <batch>`
  lo riattiva e `mcat_tag_jobs_retry <job>` rimette in coda un lavoro
  `review` o `failed`. In caso di successo rispondono con `OK`.
- `mcat_tag_jobs <batch>` elenca le modifiche del lotto, dalla più recente,
  con gli stessi campi di `mcat_tag_changes <id>` senza i file. Serve a
  vedere quanti album e file si possono ancora annullare e l'esito di un
  annullamento.
- `mcat_tag_undo_batch <batch>` annulla il lotto, tranne se è `active`
  (`ACK 50`: va prima fermato). Risponde subito con `batch`, il nuovo lotto
  `done` con etichetta "Undo of batch N" e senza lavori, e `operations`, il
  numero di operazioni da annullare. Se nessuna ha più nulla da annullare
  risponde `nothing to undo`. Un solo annullamento di lotto alla volta
  (`ACK 56`).

### Annullare un lotto

Un thread dedicato annulla le operazioni dalla più recente. Ognuna passa
dalla stessa ammissione di `mcat_tag_undo` (dupes, edizioni, stato), crea
l'operazione di annullamento collegata al nuovo lotto, scrive e riscansiona
con `run_tag_change`, poi rilascia l'ammissione. Se l'ammissione è occupata
da un'altra modifica, una scansione o un cestino, il thread aspetta su
`Queue::wait` e si sveglia quando uno di loro finisce, senza polling. Il
lavoratore della coda non prende nuovi lavori finché l'annullamento è in
corso e il lavoro che sta cercando viene rimesso in coda. I file cambiati
dopo la scrittura restano come sono: l'operazione di annullamento li
registra come `conflict`. L'esito per file è in `mcat_tag_changes <id>`
di ciascuna operazione.

L'avanzamento è `undo_remaining` nel lotto dell'annullamento in
`mcat_tag_jobs`, con un evento `mcat_tag` a ogni operazione. Lo stato vive in
memoria. Se il daemon si chiude, il giornale ripara l'operazione in corso
come per ogni modifica; le altre non partono da sole al riavvio. Ripetere il
comando le annulla, perché quelle già annullate vengono saltate.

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
