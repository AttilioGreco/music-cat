# Riconoscere gli album e sistemare i tag

Stato: fatte le fasi 1-5 (abbinamento, ricerca su MusicBrainz, `mcat tag`, confronto con beets, pagina "Fix tags"). La scrittura (fase 6) è sul ramo `retag`, in revisione; uscirà dopo la prima release.

## Perché
Una parte della libreria ha tag mancanti o sbagliati. beets risolve il problema
da anni: abbiamo letto il suo codice (commit `b78dc2b`, licenza MIT) per
riprendere il metodo senza reinventarlo e senza dipendere da Python.

# Parte 1: cosa abbiamo capito

## Come riconosce un album beets
beets non parte dall'audio: confronta i tag di una cartella intera con
MusicBrainz. Dodici titoli con dodici durate indicano un disco molto meglio di
una canzone sola.

1. Prende artista e album più frequenti tra i file.
2. Se i file hanno già un ID MusicBrainz concorde, parte da quello. Altrimenti
   cerca artista e album e scarica 5 proposte: circa 6 richieste ad album, una
   al secondo.
3. Per ogni proposta trova l'abbinamento file-traccia col costo totale minore.
   Funziona anche con numeri sbagliati o file fuori ordine.
4. Calcola una distanza da 0 (uguale) a 1 (diverso), media pesata delle differenze.
5. Sotto 0,04 la proposta è "forte", fino a 0,25 "media". Se mancano o avanzano
   brani non è mai "forte".

Pesi principali:

| Cosa | Peso |
|---|---|
| ID album, ID brano (se presenti) | 5 |
| Artista, album, titolo del brano | 3 |
| Durata, insieme dei brani, artista del brano (solo raccolte) | 2 |
| Anno, numero di traccia, disco | 1 |
| Brano mancante / brano in più | 0,9 / 0,6 |

Durate: nessuna penalità fino a 10 secondi di differenza, massima da 40.
Testi: distanza di Levenshtein senza accenti, maiuscole e punteggiatura; "The",
"feat." e il testo tra parentesi contano meno.

L'impronta audio (plugin `chroma`) è un aiuto in più: AcoustID dice in quali
dischi compare ogni brano, e un disco viene proposto solo se vi compare più
del 60% dei file.

## Cosa non copiare
- **Nessun annullamento trovato:** scrive i tag nei file senza salvare i vecchi.
- **Dischi multipli:** la sua regola vede un "CD 2012" in `[SACD] (2012 ...`.
- **Titolo dal nome del file:** utile, ma ambiguo. `Artista - Titolo` e
  `Titolo - Artista` sono indistinguibili: può essere solo un suggerimento.
- Spostamento dei file, database separato, sistema di plugin.

## La libreria reale
Lettura dei tag del 19 dicembre, dopo la pulizia dei doppioni:

- 4438 file, 20 non leggibili dallo strumento usato; 618 cartelle con musica.
- 359 cartelle con almeno 3 brani (4129 brani). 326 hanno un solo album e
  titolo, artista e album sempre presenti: pronte per la ricerca. Presenti non
  vuol dire corretti.
- 213 brani senza titolo, 46 senza artista, 363 senza album, 587 senza numero.
- 166 file hanno già un ID album MusicBrainz.

L'import con beets del 16 dicembre non è un metro di giudizio: `plugins` nella
configurazione elencava solo `fetchart` ed `embedart`, quindi MusicBrainz era
spento.

## Prova del 19 dicembre
beets 2.15 con MusicBrainz acceso, in sola lettura, su 30 gruppi scelti a caso dentro
ogni categoria (pochi i casi difficili, quindi non è una stima sull'intera libreria).
Album giudicato da titolo ed elenco dei brani, senza ascoltare.

| Esito | Gruppi |
|---|---|
| Prima proposta con l'album giusto | 24 (19 "forti", 4 "medie", 1 senza raccomandazione) |
| Nessun album plausibile, e beets non ne consiglia uno | 1 |
| Nessun nome di album nei tag, ricerca impossibile | 4 |
| Server MusicBrainz sovraccarico anche al secondo tentativo | 1 |

Nessuna proposta "forte" con l'album sbagliato. Cosa ne ricaviamo:
- **Edizioni:** spesso 3-5 sono alla pari al 100%. Conferma il raggruppamento per album.
- **503:** tre ricerche su 26 fallite al primo giro. beets le mostra come "nessun
  risultato"; noi dobbiamo dire "server occupato, riprova" e attendere di più.
- **Cinque proposte possono non bastare:** per *The Who Sell Out* (23 brani) e *Warren
  Zevon* (26) non c'era un'edizione completa adatta. Trovato l'album, cercare fra le
  sue edizioni quelle con un numero di brani vicino.
- **Note nel titolo**, come `Coda (Swan Song 20P2-2030, Japan)`: se la ricerca non dà
  risultati, riprovare senza la parentesi finale.
- **Anno originale:** quello di MusicBrainz non è sempre migliore (*Honkin' on Bobo*
  risulta 2003, l'edizione 2004). Va mostrato come ogni altra modifica.

Non ancora provato: tag presenti ma sbagliati.

## Confronto del 20 dicembre
Gli stessi 30 gruppi cercati con `mcat tag`, in sola lettura e senza modificare file.
Dopo le due correzioni sotto, ripetendo le ricerche fallite per server occupato:

| Esito | Gruppi |
|---|---|
| Stesso album trovato da beets | 24 |
| Album giusto dove beets aveva fallito (*Houses of the Holy*, server occupato) | 1 |
| Niente da confrontare: cartella mista, nomi di album assenti o senza riscontro | 5 |

- Nessuna proposta "forte" con l'album sbagliato. Nei 5 casi senza riscontro la fiducia
  è sempre "bassa" o "nessuna".
- *The Who Sell Out* (23 brani) e *Warren Zevon* (26) hanno ora l'edizione completa:
  da 82% e 74% con beets a oltre 99%.
- **Corretto:** un artista sbagliato o mancante in un brano faceva cercare l'album fra le
  raccolte (*Thirty Years of Maximum R&B*). Ora conta come raccolta solo se nessun
  artista ha almeno metà dei brani.
- **Corretto:** MusicBrainz risponde spesso 503; aggiunto un quarto tentativo dopo 24 s.

Pesi e soglie restano quelli di beets. Il campione è lo stesso usato per progettare la
ricerca: non prova che vada bene su tutta la libreria.

# Parte 2: come lo implementerei

## Obiettivi
- Da un album o da una cartella: cercare, confrontare vecchio e nuovo, confermare, e
  poter annullare.
- Dalla GUI e da `mcat`.
- Programma per chiunque, non solo per questa libreria: niente chiavi utente,
  contatti o percorsi personali nel codice. Quello che cambia da utente a utente sta nella
  configurazione.

## Cosa non fa
- Non parte da solo e non accetta proposte da solo, nemmeno al 100%.
- Non lavora su tutta la libreria con un clic: un album alla volta.
- Correggere i tag non rinomina, non sposta e non cancella file, e non cambia le
  copertine. Riordinare i file è un'azione a parte, vedi "Riordino dei file".

## Strade considerate
1. Lanciare beets dal daemon: pronto, ma richiede Python, un secondo database e
   un dialogo pensato per il terminale.
2. Tradurre beets per intero: quasi tutto sarebbe codice inutile per noi.
3. **Proposta: riscrivere in Rust solo ricerca, abbinamento e punteggio**, con la
   stessa divisione dei doppioni: logica in `mcat-core`, comandi nel daemon, GUI e
   CLI come client. Pesi e soglie di partenza sono quelli di beets, citato nel codice.

## Quali file riconoscere
La [GUI attuale](../../../crates/mcat-gui/src/mpd/library.rs#L307) raggruppa
per artista, album e directory ed esclude i brani senza album. Una cartella può
contenere più album (qui 14, con 169 brani) e un album può occupare più cartelle.
In 198 cartelle nessun brano ha l'album. Per questo la ricerca
parte da **un gruppo esplicito di file**.

- Dalla pagina di un album si parte dai soli brani della pagina. La GUI non ha una
  pagina delle cartelle: all'inizio quelle, e i file privi di tag, si trattano dalla CLI.
- Se una cartella contiene più album, si sceglie quale gruppo cercare.
- Si propone di unire le sottocartelle come `Disc 1` e `CD 2` solo se il marcatore
  è una parola intera e il numero ha una o due cifre. Si mostra il gruppo prima
  della ricerca, soprattutto se i tag indicano più album.
- Il daemon verifica che i file appartengano alla libreria e fissa l'elenco per
  tutta la ricerca. Cambiare selezione genera una nuova ricerca. I file aggiunti
  alla cartella dopo l'anteprima restano esclusi.

## Ricerca e identificativi
Il [modello Track](../../../crates/mcat-core/src/library.rs#L38) oggi non espone
gli ID MusicBrainz. Per la prima versione si propone di leggerli dai file del
gruppo insieme ai tag originali, distinguendo questi livelli.

| ID MusicBrainz | Cosa identifica |
|---|---|
| Release Group | Album che raccoglie più edizioni |
| Release | Edizione specifica da proporre |
| Recording | Registrazione che può comparire in più edizioni |
| Release Track | Traccia in una specifica edizione |
| Artist | Artista, distinguendo i crediti del brano da quelli dell'album |

1. Se gli ID Release presenti concordano, cercare prima quell'edizione. Se gli
   ID sono discordanti o l'edizione è incompatibile, segnalarlo e proseguire.
2. Cercare per artista e album prevalenti nei tag.
3. Se mancano dati, suggerire artista e album dalle directory e titoli dai nomi
   dei file. Mostrare la provenienza e chiedere conferma prima di inviare a
   MusicBrainz valori ricavati dai percorsi. I titoli servono al confronto locale.
4. Permettere sempre di correggere artista e album o indicare un Release ID.
   Conservare la provenienza dei suggerimenti per poter aggiungere AcoustID.

## Abbinamento e interpretazione del punteggio
Usare l'algoritmo ungherese per minimizzare il costo totale delle coppie
file-traccia, prevedendo anche file senza corrispondenza e tracce mancanti.
I file senza corrispondenza restano invariati. GUI e CLI mostrano tre indicatori distinti.

- **Somiglianza** calcolata come `100 × (1 − distanza)`. È una misura della
  corrispondenza dei metadati, senza valore di probabilità.
- **Completezza** con il numero di coppie, di file esclusi e di tracce mancanti.
  Una proposta incompleta non riceve mai la raccomandazione forte.
- **Ambiguità** fra album diversi, quando la seconda voce è vicina alla prima. Lo
  scarto si calcola prima di arrotondare e la soglia si calibra sul campione.

I dischi famosi hanno molte edizioni quasi identiche: un avviso per ognuna
comparirebbe quasi sempre e non verrebbe più letto. Perciò le proposte si
raggruppano per Release Group: **una voce per album**, con le edizioni dentro e la
più somigliante già scelta. L'anno proposto è quello di uscita originale. Se
l'edizione resta incerta lo si scrive accanto alla voce, senza allarme.

## Moduli proposti
- `mcat-core/src/tagger.rs`: raggruppamento, confronto, abbinamento e punteggio,
  verificabili senza rete.
- `mcat-core/src/retag.rs`: scrittura, registro e annullamento.
- `mcatd/src/tagger.rs`: client MusicBrainz e una ricerca alla volta in background.
  Almeno un secondo tra le richieste di tutto il daemon, timeout, attesa più lunga
  dopo un 503. Le risposte restano in memoria fino al riavvio; gli abbinamenti si
  ricalcolano sempre sui file correnti.

Un file si divide in moduli solo quando cresce troppo. Una cache su disco si
aggiunge solo se quella in memoria si rivela insufficiente.

**Dipendenze nuove:** `ureq` per HTTPS, `deunicode` per gli accenti. `strsim` e
`serde_json` sono già nel `Cargo.lock`. Per l'abbinamento, una libreria esistente
oppure una funzione piccola: si decide scrivendolo.

## Scrittura sicura
È il punto più delicato: oggi il daemon non modifica mai i file musicali.

1. Si scrivono solo i campi modificati e mostrati nell'anteprima: titolo, artista, album,
   artista dell'album, anno, traccia, disco e ID MusicBrainz. Il resto (genere,
   copertina, commenti) deve rimanere identico.
2. Registrare nel database l'operazione e lo stato di ciascun file. Conservare
   i valori originali, inclusi campi assenti e multipli. I soli valori mostrati
   in anteprima possono perdere dettagli come la data completa o il totale
   delle tracce. Niente backup integrale: un album FLAC occupa centinaia di MB.
   L'annullamento ripristina quindi i tag, non il file byte per byte.
3. Lavorare su una copia temporanea nella stessa cartella, un file alla volta.
   Rileggerla, verificare i nuovi valori e la conservazione di audio, copertine
   e altri tag. Se il formato non permette una verifica affidabile, saltare il file.
4. Salvare gli hash dell'originale e della copia verificata prima della rinomina
   atomica. Ricontrollare l'originale subito prima di sostituirlo. Saltare e
   segnalare file illeggibili, collegamenti e file cambiati dalla ricerca.
   Registrare l'esito di ciascun file e proseguire sugli altri.
5. Per annullare, trattare solo i file effettivamente scritti il cui hash
   coincide ancora con quello successivo alla modifica. Usare le stesse
   precauzioni della scrittura e segnalare eventuali conflitti.

### Registro e recupero dopo un'interruzione
Schema minimo proposto nel database esistente.

```text
retag_operations(id, created_at, status, release_mbid, undo_of)
retag_files(operation_id, path, original_tags, hash_before, hash_after, status)
```

La rinomina e l'aggiornamento del database sono due operazioni distinte. Al
riavvio, per ogni file rimasto in preparazione, confrontare il contenuto con
i due hash. Se coincide con l'originale, la scrittura non è avvenuta. Se coincide
con la copia, registrarla come completata. Negli altri casi segnalare un
conflitto senza sovrascrivere nulla.

L'annullamento è una normale operazione al contrario (`undo_of`), con le sue righe e
i suoi hash: usa lo stesso codice e lo stesso recupero.

Dopo scrittura, annullamento o recupero, invalidare nel database la data dei soli
file interessati e far partire una scansione incrementale, che così li rilegge. La [scansione incrementale](../../../crates/mcat-core/src/library.rs#L243)
confronta i tempi di modifica al secondo e può saltare un annullamento immediato.

## Protocollo
Sintassi indicativa, con avvisi tramite `idle`.

- `mcat_tag_search GRUPPO` restituisce un ID ricerca. Il gruppo identifica una
  cartella o una selezione di file della libreria. Consentire come parametri
  facoltativi artista e album oppure un Release ID.
- `mcat_tag RICERCA` restituisce stato e proposte. `mcat_tag_cancel RICERCA`
  interrompe solo la ricerca indicata, anche con GUI e CLI aperte insieme.
- `mcat_tag_tracks RICERCA PROPOSTA` mostra tutti i valori vecchi e nuovi,
  i file esclusi e le tracce mancanti.
- `mcat_tag_apply RICERCA PROPOSTA` applica l'abbinamento mostrato e restituisce
  l'ID modifica e gli esiti per file. `mcat_tag_undo MODIFICA` annulla quella modifica.

Il daemon rifiuta riferimenti superati. Il client può correggere la query ma
non inviare tag da scrivere. Ricerca, cancellazione della ricerca, scrittura e
annullamento sono riservati ai client locali, come per il cestino dei doppioni.

## GUI
Pulsante "Fix tags" nella pagina dell'album, visibile solo se il daemon annuncia i
comandi. La selezione libera dei brani può arrivare dopo.

    Fix tags: Nevermind                                        [ Stop ]
      (•) 97%  Nirvana - Nevermind   1991 · 12 of 12 songs
               Edition: [ 1991 · CD · US  v ]   5 similar editions
      ( ) 61%  Nirvana - Nevermind, It's an Interview   1992 · 4 of 12 songs

      #   Now                     New
      1   smells like teen spirt  Smells Like Teen Spirit
      2   In Bloom                In Bloom
                                               [ Write 12 songs ]

Evidenziare ogni campo modificato, compresi gli ID. Sotto il 75% compare
"Not sure". Mostrare anche gli avvisi di incompletezza e ambiguità indipendentemente
dalla percentuale. Consentire una nuova ricerca manuale e l'annullamento dalla
schermata con il riepilogo della modifica.

## CLI
`mcat tag CARTELLA` cerca ed elenca le proposte con gli ID e gli avvisi.
Prevedere anche la selezione di file e gli stessi parametri di ricerca della GUI.
`mcat tag --apply RICERCA PROPOSTA` mostra le differenze e chiede conferma.
`mcat tag --undo MODIFICA` identifica esplicitamente l'operazione da annullare.

## Servizi esterni e configurazione

| Servizio | Registrazione | Quando serve |
|---|---|---|
| MusicBrainz | Nessuna chiave per le ricerche; chiede un contatto nello User-Agent | Subito |
| AcoustID, chiave applicazione | Una volta sola, dallo sviluppatore; viaggia col programma | Fase 8 |
| AcoustID, chiave utente | Ogni utente, gratis; obbligatoria per le ricerche dal 1 gennaio 2027 | Fase 8 |

Entrambi i servizi sono gratuiti solo per uso non commerciale. Regole verificate il
19 dicembre 2026 su [AcoustID](https://acoustid.org/webservice) e
[MusicBrainz](https://musicbrainz.org/doc/MusicBrainz_API).

Sezione facoltativa nel `config.toml` del daemon:

```toml
[musicbrainz]
url = "https://musicbrainz.org"      # o un proprio mirror
contact = "https://example.org/me"   # URL o email, facoltativo

[acoustid]
user_key = "..."                      # senza chiave l'impronta audio è spenta
```

- Ogni utente mette i propri valori. Il repository non contiene chiavi degli utenti.
- Chiave applicazione di music-cat, già registrata: `3Uwj89O5pI`. Va in una costante
  del codice nella fase 8. Non è un segreto: AcoustID chiede di distribuirla col
  programma. Chi pubblica una versione derivata deve registrare la propria.
- Se `contact` manca, lo User-Agent porta l'indirizzo del progetto,
  `https://music-cat.crazylinux.it`. La ricerca funziona anche senza configurazione.
- Il limite di una richiesta al secondo non si può togliere per `musicbrainz.org`.
- La chiave utente viaggia nell'header `Acoustid-User-Key`, mai nell'URL, e resta nel daemon: non compare nei log, nei messaggi di errore o nelle
  risposte ai client. La GUI sa solo se è presente, e in caso spiega come averla.
- Per ora la chiave si scrive nel file. Un campo nelle impostazioni della GUI verrà
  insieme alla pagina delle impostazioni, accettato solo dalla stessa macchina.

**Privacy:** a MusicBrainz arrivano artista e album, o l'ID; mai percorsi o audio. Ad
AcoustID arriveranno solo impronta e durata.

## Ordine dei lavori
0. **Prova con beets su 30 album**, in sola lettura, con configurazione e database
   temporanei: album ben taggati, raccolte, dischi multipli, tag incompleti, cartelle
   miste. Si giudica soprattutto se è giusto l'album; l'edizione solo quando è nota.
1. Modello dati, selezione, abbinamento e punteggio in `mcat-core`.
2. Client MusicBrainz, configurazione e comandi di ricerca.
3. CLI in sola lettura per ripetere la prova sullo stesso campione.
4. Confrontare i risultati con beets e con le edizioni verificate. Contare
   album corretti, edizioni corrette, casi ambigui e ricerche senza risultati.
   **Esaminare soprattutto le proposte forti errate** e rivedere pesi e soglie
   prima di abilitare la scrittura.
5. GUI con selezione, proposte e anteprima, ancora in sola lettura.
6. Scrittura, recupero e annullamento in GUI e CLI, con revisione indipendente.
7. Riordino dei file su richiesta, con un progetto suo.
8. In un progetto successivo, impronta audio con `fpcalc` e AcoustID per album e
   singoli dubbi, incluse le canzoni da YouTube. Serve la chiave dell'utente.

## Riordino dei file
Richiesto dall'utente il 19 dicembre: mettere i file in ordine come fa beets, **solo
su richiesta esplicita**. Avrà un progetto suo prima del codice; punti fermi:

- È un comando separato ("Organize files", `mcat organize`). Scrivere i tag non lo fa
  mai partire, e non esiste un'opzione per renderlo automatico.
- Si vede prima l'elenco completo "da → a", poi si conferma.
- Lo schema dei percorsi sta nella configurazione, con voci separate per album, raccolte
  e brani singoli. Proposta iniziale: `$albumartist/$year - $album/$disc-$track - $title`.
- Solo rinomine dentro la cartella della musica, senza copie. Mai sovrascrivere: se la
  destinazione esiste, il file resta dov'è e viene segnalato.
- I brani senza i tag necessari restano dove sono.
- Copertine e altri file seguono l'album solo se tutta la cartella si sposta insieme.
- Playlist e coda vengono aggiornate, come per i doppioni.
- Registro e annullamento, come per i tag.

## Verifica
- Selezione e punteggio devono coprire accenti, "feat.", file fuori ordine,
  tracce mancanti o in più, raccolte, dischi multipli, il caso `[SACD] (2012`,
  edizioni quasi equivalenti, ID discordanti e file senza album.
- Usare risposte MusicBrainz salvate su file, senza rete nei test. Verificare
  correzione manuale, assenza della chiave dai log e rifiuto di comandi riferiti a
  ricerche superate con GUI e CLI concorrenti.
- Su copie usa e getta di FLAC, MP3 e M4A confrontare audio decodificato,
  copertine, campi multipli e tag estranei prima e dopo. Provare anche spazio
  esaurito, modifiche esterne, errore a metà album e riavvio immediatamente
  prima e dopo la rinomina, sia in scrittura sia in annullamento.
- Scrivere e annullare nello stesso secondo e verificare che database e file
  concordino. Verificare che i file esclusi rimangano intatti.
- Su `~/Music` scrive solo l'utente.
