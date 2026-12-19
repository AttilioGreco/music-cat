# Riconoscere gli album e sistemare i tag

Stato: proposta, da approvare. Non c'è ancora codice.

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
spento. **Non sappiamo ancora quanto il metodo funzioni su questa musica.**

# Parte 2: come lo implementerei

## Obiettivi
- Da un album: cercare, vedere le proposte con la percentuale, confrontare
  vecchio e nuovo, confermare, e poter annullare.
- Dalla GUI e da `mcat`.

## Cosa non fa
- Non parte da solo e non accetta proposte da solo, nemmeno al 100%.
- Non lavora su tutta la libreria con un clic: un album alla volta.
- Non rinomina, non sposta e non cancella file. Non cambia le copertine.

## Strade considerate
1. Lanciare beets dal daemon: pronto, ma richiede Python, un secondo database e
   un dialogo pensato per il terminale.
2. Tradurre beets per intero: quasi tutto sarebbe codice inutile per noi.
3. **Proposta: riscrivere in Rust solo ricerca, abbinamento e punteggio**, con la
   stessa divisione dei doppioni: logica in `mcat-core`, comandi nel daemon, GUI e
   CLI come client. Pesi e soglie di partenza sono quelli di beets, citato nel codice.

## Pezzi
**`mcat-core/src/tagger.rs`**, senza rete, quindi facile da provare:
- confronto tra testi, distanza tra brani, abbinamento, punteggio;
- da una cartella ai brani dell'album, unendo `Disc 1`, `CD 2` e simili solo se il
  marcatore è una parola intera e il numero ha una o due cifre.

**`mcat-core/src/retag.rs`**: scrittura dei tag e annullamento.

**`mcatd/src/tagger.rs`**: client MusicBrainz, una ricerca alla volta in background.
- Almeno un secondo tra una richiesta e l'altra, per tutto il daemon; timeout;
  attesa più lunga se il server risponde 503.
- Le risposte restano in memoria: riaprire lo stesso album non rifà le richieste.

**Dipendenze nuove:** `ureq` per HTTPS, `deunicode` per gli accenti. `strsim` e
`serde_json` sono già nel `Cargo.lock`. Per l'abbinamento, una libreria esistente
oppure una funzione piccola: si decide scrivendolo.

## Scrittura sicura
È il punto più delicato: oggi il daemon non modifica mai i file musicali.

1. Si scrivono solo i campi mostrati nell'anteprima: titolo, artista, album,
   artista dell'album, anno, traccia, disco e ID MusicBrainz. Il resto (genere,
   copertina, commenti) deve rimanere identico.
2. Prima si salvano i valori vecchi in una tabella del database.
3. Si lavora su una copia temporanea nella stessa cartella, la si rilegge, si
   controlla che durata e altri tag siano intatti, poi sostituisce l'originale con
   una rinomina atomica. Un file alla volta: serve poco spazio libero.
4. File illeggibili, collegamenti, o file cambiati dopo la ricerca vengono saltati
   e segnalati. Un errore non ferma gli altri.
5. L'annullamento ripristina i valori vecchi, ma salta i file modificati nel
   frattempo da altri programmi.

Alla fine parte una sola scansione incrementale.

## Protocollo
`mcat_tag_search CARTELLA`, `mcat_tag_cancel`, `mcat_tag` (stato e proposte),
`mcat_tag_tracks RICERCA PROPOSTA` (vecchio e nuovo), `mcat_tag_apply RICERCA
PROPOSTA`, `mcat_tag_undo MODIFICA`. Avvisi con `idle`.
Il client non manda mai i tag da scrivere, solo il numero della proposta; una
ricerca superata viene rifiutata. Ricerca, scrittura e annullamento sono accettati
solo da client sulla stessa macchina, come per il cestino dei doppioni.

## GUI
Pulsante "Fix tags" nella pagina dell'album, visibile solo se il daemon annuncia i
comandi.

    Fix tags: Nevermind                                        [ Stop ]
      (•) 97%  Nirvana - Nevermind   1991 · CD · US · 12 songs
      ( ) 88%  Nirvana - Nevermind   2011 · CD · 2 discs · 1 song missing

      #   Now                     New
      1   smells like teen spirt  Smells Like Teen Spirit
      2   In Bloom                In Bloom
                                               [ Write 12 songs ]

Le differenze sono evidenziate. Sotto il 75% compare "Not sure". Se non si trova
nulla si correggono a mano artista e album e si riprova.

## CLI
`mcat tag CARTELLA` cerca ed elenca; `--apply N` mostra le differenze e chiede
conferma; `mcat tag --undo` annulla l'ultima modifica.

## Privacy
A MusicBrainz arrivano artista e album, o l'ID; mai percorsi o audio. MusicBrainz
chiede anche un contatto nell'intestazione del programma: **da decidere con
l'utente** quale mettere, per esempio l'indirizzo di un repository pubblico. Non si
usa la sua email senza un permesso esplicito.

## Ordine dei lavori
0. **Prova con beets** su una decina di album, con configurazione e database
   temporanei, senza scrivere nei file. Se i risultati sono scarsi si rivede il piano.
1. Confronto e punteggio in `mcat-core`.
2. Client MusicBrainz e comandi di ricerca: a questo punto è tutto in sola lettura.
3. Pagina GUI con proposte e anteprima, ancora senza scrittura.
4. Scrittura e annullamento, con revisione indipendente.
5. CLI.
6. Dopo, con un progetto a parte: impronta audio con `fpcalc` e AcoustID per album e
   singoli dubbi. Serve una chiave gratuita. È il caso delle canzoni da YouTube.

## Verifica
- Punteggio: accenti, "feat.", file fuori ordine, brano mancante, raccolte, dischi
  multipli, il caso `[SACD] (2012`. Confronto con le percentuali di beets del passo 0.
- MusicBrainz: risposte salvate su file; i test non usano la rete.
- Scrittura: copie usa e getta di FLAC, MP3 e M4A. Audio decodificato, copertina e altri
  tag identici prima e dopo; annullamento; errore a metà; file cambiato.
- Su `~/Music` scrive solo l'utente.
