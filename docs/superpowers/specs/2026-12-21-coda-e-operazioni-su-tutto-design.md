# Coda di lavoro e operazioni su tutto

## Perché
Con una raccolta reale l'utente vuole fare le cose in blocco: togliere tutti i doppioni,
correggere i tag di tutti gli album. Oggi si procede un gruppo o un album alla volta, con
una conferma per ciascuno, e sulla raccolta di `~/Music` diventa impraticabile.
MusicBrainz accetta circa una richiesta al secondo, quindi correggere migliaia di album
richiede ore: serve una coda che lavori in sottofondo, sopravviva ai riavvii e rispetti il sito.

## Obiettivi
- Duplicati: "Cestina tutte le copie" in un clic, dalla GUI e da `mcat dupes`.
- Tag: selezionare più album (o tutti) e correggerli in un clic, senza dialogo di conferma.
- Una coda nel daemon, salvata nel database, con avanzamento, Ferma e Riprendi.
- Un intero lotto di tag si annulla con un clic.

## Cosa non fa
- Non scrive tag sugli album incerti: li mette in "da controllare a mano".
- Non svuota il cestino e non cancella definitivamente.
- Non usa altri servizi oltre a MusicBrainz e al suo Cover Art Archive. AcoustID (fase 8) userà la stessa coda più avanti.
- Non tocca le "Other editions": il pulsante su tutto vale per le copie identiche.
  Si aggiunge dopo, se serve.

## Cosa cambia rispetto ai progetti precedenti
- `2026-12-19-doppioni-design.md` diceva "non agisce su tutti i gruppi con un solo clic".
  Decisione dell'utente del 2026-12-21: l'azione su tutto si fa, senza conferma.
- `2026-12-19-riconoscimento-album-design.md` voleva anteprima e conferma per ogni scrittura.
  Per i lotti la sicurezza la danno la regola sugli incerti e l'annullamento del lotto, non il dialogo.
  La scrittura di un singolo album dalla sua pagina resta com'è, con anteprima e conferma.

## Strade considerate
1. Ciclo nel client (GUI o CLI) che chiama i comandi esistenti un album alla volta.
   Semplice, ma si ferma se chiudi la finestra e non riprende dopo un riavvio.
2. Ricerche parallele nel daemon. Più veloce, ma viola il limite di MusicBrainz.
3. **Scelta: una coda nel daemon, salvata in SQLite, con un solo lavoratore.**
   Sopravvive a chiusure e riavvii, rispetta il limite del sito e riusa ricerca, scrittura,
   giornale e ripristino della fase 6. Costo: due tabelle nuove e qualche comando nuovo.

## Duplicati: cestina tutto
- Nuovo comando `mcat_dupes_trash_all <scan> <group>:<keep>...`. Il client manda, per ogni
  gruppo incluso, la cartella da tenere: quella selezionata nella GUI, di partenza la prima.
- Il daemon usa lo stesso spostamento di `mcat_dupes_trash`, un gruppo dopo l'altro, con le
  stesse verifiche: ricontrollo del contenuto, almeno una copia resta, niente hardlink e link.
  Un solo stato `trashing` con avanzamento complessivo e un solo resoconto alla fine.
- GUI: pulsante "Move all other copies to trash" sopra i gruppi, attivo quando la ricerca è
  `done`. Nessun dialogo. Ogni gruppo ha una casella "Include", attiva di partenza.
- CLI: `mcat dupes --trash-all [--keep K]`. K vale per tutti i gruppi, di partenza 1.
- Ferma interrompe tra un file e l'altro, come oggi.

## Servizio di ricerca
Decisione dell'utente del 2026-12-21: la ricerca sta dietro un trait, così un domani si può
provare un servizio proprio (gRPC o altro), più veloce, e smettere di pesare su MusicBrainz.
- Trait `metadata::Backend` con le tre operazioni usate oggi: `search`, `release`, `editions`.
  Errori e tipi restituiti non dipendono da MusicBrainz. Il daemon usa solo il trait.
- Configurazione: `[metadata] backend = "musicbrainz"`, che è anche il valore di partenza.
  Un nome sconosciuto è un errore all'avvio. `[musicbrainz]` resta per `url` e `contact`.
- Ritmo, tentativi e cache appartengono al singolo servizio: un servizio proprio non ha
  bisogno di una richiesta al secondo.
- Per ora esiste solo MusicBrainz: niente gRPC e niente parte cloud finché non serve.

### Attese e tentativi
- Si riprova per 429, ogni 5xx, timeout ed errori di rete. Non si riprova per 404, altri 4xx,
  risposte non valide o annullamento.
- Attese: 1,2 s, poi ogni volta × 1,4, fino a un massimo di 30 s. Se fallisce anche il
  tentativo dopo l'attesa di 30 s, la richiesta è fallita. Sono 11 attese, circa 2 minuti.
- A ogni attesa si aggiunge una parte casuale tra 0 e 20%, così più installazioni non
  riprovano tutte nello stesso istante.
- `Retry-After`, se più lungo dell'attesa, ha la precedenza (al massimo 60 s).
- Ogni tentativo fallito finisce nel log del daemon a livello `warn`: motivo, numero del
  tentativo e attesa. Anche la rinuncia finale.
- L'annullamento interrompe subito l'attesa.

## Coda dei tag
### Tabelle
- `tag_batches(id, created_at, label, status)`: un lotto è un clic, cioè "questi album".
  `status`: `active`, `stopped`, `done`.
- `tag_jobs(id, batch_id, position, directory, artist, album, status, reason, operation_id)`.
  `directory`, `artist` e `album` identificano l'album come la pagina "Fix tags" di oggi.
  `status`: `queued`, `running`, `written`, `unchanged`, `review`, `failed`, `skipped`.
- `retag_operations` riceve la colonna `batch_id`, che può essere nulla, per annullare il lotto.
- Un album già sistemato (`written` non annullato, o `unchanged`) non torna in coda: una seconda
  passata non rifà le stesse richieste. `--force` lo rimette in coda, tag e copertina insieme.
  Deciso il 2026-12-22 al posto di una cache su disco di MusicBrainz.

### Lavoratore
- Un solo compito nel daemon prende il lavoro `queued` più vecchio del lotto attivo e lo porta a
  termine prima del successivo. Al massimo una richiesta al secondo verso MusicBrainz:
  il client attuale già le mette in fila.
- La coda riusa la ricerca di «Fix tags». Può recuperare l'edizione indicata nei tag e calcola
  le distanze senza usare gli ID MusicBrainz dei file.
- Richiede confidenza `strong` per il miglior risultato, un abbinamento completo e una distanza
  inferiore a `0,20` per ogni coppia. Se un altro gruppo è a meno di `AMBIGUOUS_GAP` e ci sono
  modifiche, l'album va in `review`.
- Tra le proposte del gruppo migliore confronta le edizioni complete a meno di `AMBIGUOUS_GAP`
  dalla migliore e scrive solo i valori proposti da tutte per lo stesso file e campo. I tag
  discordanti restano intatti.
- Non scrive mai l'ID dell'edizione né quelli delle sue tracce: la ricerca scarica solo i primi
  risultati e un'edizione identica può mancare. Scrive gli ID del brano e del gruppo. Il giornale
  registra una stringa vuota come edizione.
- Un titolo cambia solo nelle maiuscole o nella punteggiatura. Se cambiano le parole ("(remix)",
  una versione dal vivo, due parti fuse in una) il titolo e l'ID del brano restano quelli del file
  e si scrivono gli altri campi. Un brano con un titolo senza lettere né cifre manda l'album in `review`.
- Se la cartella della musica non c'è (disco non montato) la coda aspetta e riprova ogni
  30 secondi, senza consumare i lavori.
- Prima della ricerca verifica artista e titolo dell'album dai tag su disco usando la chiave della
  libreria. Se l'artista dell'album è vuoto usa l'artista del brano. Controlla la cartella e le
  sottocartelle dei dischi con le estensioni della scansione. Un file audio fuori indice manda
  l'album in `review`. Il controllo delle cartelle si ripete prima dell'ammissione.
- Sia `written` sia `unchanged` richiedono lo stesso elenco di brani in libreria e file rimasti
  invariati dalla ricerca. Se non restano modifiche l'album termina in `unchanged`. La scrittura
  usa il giornale della fase 6, salta i brani in riproduzione e registra `operation_id`.
- Lavori in `review` e scritture fallite riportano il motivo. I lavori `failed` si riprovano a mano.
- Se il servizio è ancora occupato o irraggiungibile dopo tutti i tentativi del client (vedi
  "Attese e tentativi"), il lavoro torna `queued` e il lavoratore aspetta 5 minuti.
- La pausa di 5 minuti protegge il servizio e vale per tutti i lotti: fermarne uno, riprenderlo
  o aggiungerne altri non la accorcia.
- Le ricerche che l'utente apre a mano dalla pagina "Fix tags" hanno la precedenza:
  il lavoratore aspetta che finiscano.
- Al riavvio un lavoro rimasto `running` torna `queued`. I file sono già protetti dal ripristino
  della fase 6.
- Ferma e Riprendi cambiano lo stato del lotto e restano salvati.
- Il ritmo di lettura dei file resta umano, come per le scansioni: un album alla volta,
  senza letture parallele.

### Copertine
Misura del 2026-12-21: 140 cartelle su 342 di `FROM_NAS` non mostrano la copertina. In circa 35
l'immagine c'è ma ha un nome che non riconosciamo; nelle altre manca.
- **Ricerca locale**, nel daemon, per `albumart`. Dopo i nomi di oggi: file con "front" o "cover"
  nel nome, poi l'unica immagine della cartella, poi le stesse regole nelle sottocartelle di
  scansioni ("covers", "scans", "artwork", "booklet"). Mai retro, libretto, CD o miniature.
  Non guarda nella cartella superiore: lì di solito c'è la foto del gruppo.
- **Download** da Cover Art Archive, dentro il lavoro di ogni album della coda, solo se l'album
  non ha copertina né nei brani né nella cartella. Prima l'edizione scelta, poi il suo gruppo.
- Un album incerto nei tag può avere lo stesso la copertina: se le proposte vicine sono edizioni
  dello stesso album (stesso gruppo), si usa quella del gruppo. Altrimenti niente.
- Si salva come `cover.jpg` (o `.png`) nella cartella, con scrittura atomica, mai sopra un file
  esistente e solo se è un'immagine valida. I brani non si toccano. Se la cartella contiene
  canzoni di album diversi non si scarica niente.
- Si scarica dopo che il lavoro è chiuso, senza bloccare scansioni e modifiche. Attese e
  tentativi sono quelli delle ricerche. Se il download fallisce o la copertina non c'è, i tag
  restano scritti e l'album resta sistemato: si riprova solo con `--force` (decisione
  dell'utente del 2026-12-22, niente scadenze a 30 giorni).
- Annullare il lotto manda nel cestino le copertine scaricate, se non sono cambiate.
- La GUI richiede di nuovo la copertina quando arriva.

### Annullare un lotto
- `mcat_tag_undo_batch <batch>` annulla le operazioni del lotto in ordine inverso.
  Usa l'annullamento della fase 6 per ciascuna, quindi i file modificati dopo restano e
  vengono segnalati.
- Gli annullamenti formano un nuovo lotto, visibile nella stessa pagina.
- Un lotto `active` non si annulla: il lavoratore potrebbe scrivere al suo interno, quindi va
  prima fermato. Un lotto fermato o finito sì.
- Il nuovo lotto nasce `done`, con l'etichetta "Undo of batch N" e senza lavori. Le sue operazioni
  si possono annullare a loro volta, con lo stesso comando. Le operazioni senza più nulla da
  annullare si saltano, quindi ripetere il comando non crea lavoro vuoto. Se non resta nulla,
  risposta `nothing to undo`.
- Il comando risponde subito con `batch` e `operations`. Un thread del daemon annulla le
  operazioni una alla volta, con la stessa ammissione, lo stesso giornale, la stessa scrittura e la
  stessa riscansione di `mcat_tag_undo`. Tra un'operazione e l'altra aspetta, senza ritentare a
  vuoto, se un'altra modifica dei tag, una scansione o un cestino tiene l'ammissione.
- Il lavoratore della coda non riceve nuovi lavori finché l'annullamento non finisce, e il lavoro
  in corso che non ha ancora scritto viene rimesso in coda. Non si trattiene l'ammissione per
  tutto l'annullamento, così la riproduzione e le scansioni passano tra un'operazione e l'altra.
- Un solo annullamento di lotto alla volta.
- Se il daemon si riavvia a metà, il giornale ripara la scrittura in corso come sempre. Le
  operazioni non ancora iniziate non riprendono da sole, per non scrivere sui file dopo un riavvio
  che l'utente non ha visto. Si ripete `mcat tag --undo-batch N`: le operazioni già annullate non
  hanno più nulla da annullare e restano solo le altre. L'elenco delle operazioni da fare vive in
  memoria: non serve una migrazione.

### Comandi
- `mcat_tag_queue <directory> <artist> <album> [...]`: crea un lotto con questi album.
  `mcat_tag_queue_all` mette in coda tutti gli album della libreria,
  `mcat_tag_queue_folders <directory> [...]` quelli dentro le cartelle.
- `mcat_tag_jobs [batch]`: stato dei lotti, contatori per stato, album in corso, elenco `review` e `failed`.
  Durante l'annullamento di un lotto, il lotto dell'annullamento mostra `undo_remaining`.
  `mcat_tag_jobs <batch>` elenca invece le modifiche del lotto, come `mcat_tag_changes`.
- `mcat_tag_jobs_stop`, `mcat_tag_jobs_resume`, `mcat_tag_jobs_retry <job>`, `mcat_tag_undo_batch <batch>`.

### GUI
- Pagina Albums: una casella su ogni copertina, più "Select all" e "Fix tags of selected"
  (o "Fix all tags" se non c'è selezione). Parte subito e porta alla pagina dei lavori.
- Nuova voce "Jobs" nella barra laterale: contatori (in coda, scritti, invariati,
  da controllare, errori), album in corso, tempo stimato, Ferma o Riprendi, "Undo this batch".
- L'elenco "Needs review" apre la pagina "Fix tags" di quell'album, dove si sceglie a mano.

### CLI
- `mcat tag --all`, `mcat tag --queue DIR...`, `mcat jobs` con `--stop`, `--resume`,
  `--retry ID`, e `mcat tag --undo-batch ID`.

## Interfaccia
Le schermate nuove (Albums con selezione, Jobs, Duplicates con "cestina tutto") si disegnano
prima in FigCraft, in `design/music-cat.figcraft`, insieme alle schermate attuali.
Il server FigCraft va prima collegato a questo progetto.

## Ordine di lavoro
1. Servizio di ricerca: trait, configurazione, attese e tentativi.
2. Duplicati: cestina tutto. Piccolo e indipendente, nessuna tabella nuova.
3. Copertine: ricerca locale.
4. Coda dei tag: tabelle, lavoratore, comandi, CLI, download delle copertine.
5. GUI di selezione e Jobs, dopo i disegni in FigCraft.

## Da sistemare
Emersi dalla revisione di "cestina tutto", esistevano già per il gruppo singolo:
- Windows: gli hardlink non si riconoscono e possono sembrare doppioni. Prima della release Windows.
- Se il comando del cestino si blocca, restano bloccati anche riproduzione e playlist.
- Il daemon legge righe di lunghezza illimitata: serve un tetto, soprattutto se ascolta sulla rete.
- Se un altro programma toglie la copia tenuta proprio durante lo spostamento, resta solo quella
  nel cestino.
- Seconda revisione della coda. Se un ripristino resta incompleto, per esempio perché la cartella
  della musica è sparita a metà scrittura, la coda riprova ogni 30 secondi. Fino ad allora
  restano bloccate scansioni e modifiche, non la riproduzione. Un album le cui edizioni vicine
  non concordano su nulla finisce in `unchanged` e non in `review`: i file restano intatti.
- Punto 7 della revisione della coda. Su Windows la verifica può non rilevare una modifica che
  conserva la dimensione del file e la data di ultima modifica.

## Lasciato a chi costruisce
- Come stimare il tempo rimanente.
- L'aspetto delle caselle e dei contatori, entro i disegni approvati.
