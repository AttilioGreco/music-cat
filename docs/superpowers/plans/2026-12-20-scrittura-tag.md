# Scrittura dei tag (fase 6): piano

> Esecuzione: un pezzo alla volta a `codex-executor`; controllo e commit miei dopo ogni pezzo;
> alla fine `codex-reviewer` su tutto l'intervallo.

**Obiettivo:** scrivere nei file la proposta scelta, recuperare dopo un'interruzione e annullare,
da finestra e CLI.

**Come:** `mcat-core/src/retag.rs` prepara e verifica una copia, sostituisce il file e tiene il
registro nel database. Il daemon espone i comandi. GUI e CLI mostrano, chiedono conferma e
inviano solo riferimenti, mai valori da scrivere.

**Spec:** `docs/superpowers/specs/2026-12-19-riconoscimento-album-design.md`, sezioni
"Scrittura sicura", "Registro e recupero", "Protocollo", "Verifica".

## Vincoli per tutti i pezzi
- Mai scrivere senza anteprima e conferma. Prove solo su copie temporanee, mai su `~/Music`.
- Mai lanciare `mcatd service install|uninstall|start|stop` né l'equivalente `systemctl`.
  I daemon di prova usano configurazione, database, cartella e porta temporanei.
- Non cambiano: nome e posizione dei file, copertine, audio, altri tag.
- Nessuna dipendenza nuova: `lofty`, `symphonia`, `sha2` e `serde_json` sono già nel `Cargo.lock`.
- Formati: FLAC, MP3, M4A. Gli altri vengono saltati e segnalati.
- Test senza rete e senza `ffmpeg`: piccoli file di prova in `crates/mcat-core/tests/data/`.
- Per la GUI valgono le regole di `docs/gui.md`. Testi dell'interfaccia in inglese.

## Cosa ha mostrato la prova con lofty 0.26 (file sintetici)
- Pacchetti audio, copertina, capitoli, cuesheet e campi sconosciuti restano intatti in FLAC,
  MP3 e M4A. La copia può chiamarsi `.tmp`: il formato è riconosciuto dal contenuto.
- **Perdita silenziosa:** negli M4A con i tag in stile `mdta` lofty legge zero tag, e scrivendo
  cancella quelli vecchi. Rileggere con lofty non basta ad accorgersene: vanno saltati.
- Gli MP3 con ID3v2.3 diventano 2.4: usare `WriteOptions::use_id3v23(true)` se erano 2.3.
- I campi sconosciuti non compaiono in `Tag::items()`: il confronto va fatto sui tipi concreti
  (`VorbisComments`, `Id3v2Tag`, `Ilst`).
- La lettura attuale è tollerante e può scartare campi rovinati. Per scrivere si legge con
  `ParsingMode::Strict`; se fallisce, il file si salta.
- Il tag ID3v1 in coda a un MP3 resta com'era.

## Pezzo 1: preparare una copia verificata
File: nuovo `crates/mcat-core/src/retag.rs`, `lib.rs`, `Cargo.toml`, file di prova.

```rust
pub enum Field { Title, Artist, Album, AlbumArtist, Date, Year, Track, Disc,
                 ReleaseId, ReleaseGroupId, RecordingId, ReleaseTrackId }
pub type Values = BTreeMap<Field, Vec<String>>;   // vettore vuoto = campo assente
pub fn read_values(path: &Path) -> Result<Values, Refusal>;
pub fn changes(old: &Values, release: &Release, track: &tagger::Track) -> Values;
pub fn prepare(source: &Path, temp: &Path, new: &Values) -> Result<Prepared, Refusal>;
pub struct Prepared { pub original: Values, pub hash_before: [u8; 32], pub hash_after: [u8; 32] }
```

- `changes` contiene solo ciò che cambia. Stesso anno o stesso numero: campo invariato, quindi
  una data completa non diventa il solo anno. Un valore vuoto di MusicBrainz non cancella nulla.
  `Year` si tocca solo se il file lo ha già.
- `prepare`: copia, hash, scrittura, `sync_all`, rilettura. Controlla i valori nuovi, tutti gli
  altri campi, le immagini e i pacchetti audio (confronto con `symphonia`, senza decodifica).
  Se qualcosa non torna elimina la copia e restituisce il motivo.

Test, per ogni formato: scrivi e ripristina; due `ARTIST`; data completa; `3/12`; campo
sconosciuto; copertina; file senza tag. Inoltre ID3v2.3 resta 2.3, M4A `mdta` e file troncato
vengono rifiutati, l'originale resta identico byte per byte.

## Pezzo 2: registro, sostituzione, recupero
File: `retag.rs`, `library.rs` (schema).

```text
retag_operations(id, created_at, status, release_mbid, label, undo_of)
retag_files(operation_id, path, original_tags, new_tags, hash_before, hash_after, status, reason)
```
`label` ("Artista - Album") e `new_tags` sono aggiunte alla spec: servono a elencare le modifiche
e a mostrare l'anteprima dell'annullamento anche dopo un riavvio. Stati di un file: `pending`,
`written`, `skipped`, `conflict`.

- Ordine per ogni file: copia verificata, hash salvati nel database, nuovo controllo
  dell'originale, rinomina, stato `written`, data del brano invalidata. Se il database non accetta
  gli hash, la rinomina non avviene.
- Copia: `.mcat-tag-<operazione>-<n>.tmp` nella stessa cartella; la scansione la ignora.
- Recupero per i file `pending`: senza hash, non scritto; contenuto uguale a `hash_before`, non
  scritto; uguale a `hash_after`, scritto; altro, conflitto senza toccare nulla. Elimina la copia
  rimasta. Cartella della musica non disponibile: resta `pending` e si riprova al riavvio.
- Annullamento: nuova operazione con `undo_of`, solo sui file `written` non ancora ripristinati
  il cui hash è ancora `hash_after`. Si può ripetere per i file saltati.

Test: interruzione subito prima e subito dopo la rinomina, in scrittura e annullamento; file
modificato da altri; errore a metà album; cartella non scrivibile; scrivi e annulla nello stesso
secondo, con database e file concordi.

## Pezzo 3: comandi del daemon
File: `crates/mcatd/src/tagger.rs`, `mpd.rs`.

| Comando | Risposta |
|---|---|
| `mcat_tag_apply RICERCA PROPOSTA` | `change: ID`, poi lavora in background |
| `mcat_tag_undo MODIFICA` | `change: ID` della nuova operazione |
| `mcat_tag_changes [MODIFICA]` | ultime 20 modifiche, oppure stato ed esito e valori per file |

- Solo client locali. Avvisi con `idle mcat_tag`.
- I valori e i metadati dei file sono fissati alla ricerca: un file cambiato dopo si salta.
  `mcat_tag_tracks` mostra da qui anche gli ID vecchi e tutti i valori multipli.
- Una sola modifica alla volta, mai insieme ai lavori del cestino. Occupa il turno della
  scansione: le scansioni richieste nel frattempo partono alla fine.
- Il brano caricato nel player si salta con `in use`, come per i doppioni: con Sonos il file
  viene riletto a pezzi durante l'ascolto. Il blocco della riproduzione dura solo la rinomina.
- Il recupero gira all'avvio, prima della prima scansione.

Test: client remoto rifiutato, ricerca superata rifiutata, `in use`, scansione in corso, lavori
del cestino esclusi, riavvio a metà, database aggiornato alla fine.

## Pezzo 4: CLI
File: `crates/mcat/src/tag.rs`.

- `mcat tag PERCORSO --apply N`: mostra le differenze come `--songs N`, chiede `[y/N]`, scrive,
  elenca gli esiti e il comando per annullare. Cambia rispetto alla spec
  (`--apply RICERCA PROPOSTA`): così usa lo stesso numero di `--songs`.
- `mcat tag --changes` elenca le modifiche. `mcat tag --undo ID` mostra cosa torna com'era e
  chiede conferma.
- Senza terminale non scrive. Uscita diversa da zero se qualche file è stato saltato.

## Pezzo 5: finestra
File: `crates/mcat-gui/src/mpd.rs`, `mpd/protocol.rs`, `app/tags.rs`, `app.rs`.

- Sotto l'anteprima il pulsante `Write 12 songs`, poi un dialogo di conferma come nei doppioni.
  Visibile solo se il daemon annuncia `mcat_tag_apply`; altrimenti resta "Preview only".
- L'anteprima mostra anche gli ID che cambiano.
- Durante la scrittura avanzamento; alla fine scritti, saltati con motivo e `Undo`.
- In fondo alla pagina "Recent changes", con `Undo` e conferma: funziona anche dopo un riavvio
  o se l'album ha cambiato nome.

Chiusura con screenshot della finestra vera, collegata a un daemon di prova.

## Pezzo 6: prova finale e revisione
1. Copio nello scratchpad un piccolo campione della raccolta (FLAC, MP3, M4A), a ritmo lento.
   Scrivo, annullo, confronto con strumenti esterni (`ffmpeg`, `metaflac`) e conto i file saltati.
2. `codex-reviewer` su tutta la fase; correzioni; test, clippy e CI sui tre sistemi.
3. README, sito, stato nella spec e CHANGELOG. Solo dopo la provi tu sulla tua raccolta.

## Casi da guardare nella revisione
1. Disco pieno a metà album: i file già scritti restano validi, gli altri intatti, niente copie rimaste.
2. Windows, file aperto da un altro programma: saltato e segnalato.
3. Seconda conferma sulla stessa proposta: nessun file riscritto.
4. Due annullamenti insieme, da GUI e CLI: il secondo viene rifiutato.
5. Album che cambia nome dopo la scrittura: la pagina mostra il riepilogo, non un errore.

I casi 1, 3 e 4 hanno un test nel pezzo 3, il 5 nel pezzo 5, il 2 nella CI Windows col pezzo 2.
