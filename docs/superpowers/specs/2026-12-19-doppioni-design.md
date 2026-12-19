# Doppioni: trovare e togliere le copie identiche

## Perché
In `~/Music` 1622 brani su 6051 (35 GB su 109) sono copie identiche byte per byte.
1605 stanno in cartelle doppie per intero, di solito una cartella copiata dentro se
stessa o in `attilioRaccolta`. Album e ricerca mostrano tutto due volte.

## Obiettivi
- Vedere le copie raggruppate per cartella, scegliere quale tenere, spostare le altre nel cestino.
- Farlo dalla GUI e da `mcat dupes`.

## Cosa non fa
- Non tocca brani simili ma diversi: altre edizioni, raccolte, FLAC accanto a MP3.
- Non cancella definitivamente, non svuota il cestino, non usa internet.
- Non parte mai da sola e non agisce su tutti i gruppi con un solo clic.

## Strade considerate
1. Script una tantum: rapido, ma non riutilizzabile.
2. Solo CLI: riutilizzabile, ma fuori dalla GUI.
3. **Scelta: logica nel daemon, GUI e CLI come client.** L'utente vuole il comando e
   anche la UI. Il daemon possiede già libreria, playlist e coda, e la logica resta una sola.
   Costo: comandi fuori dallo standard MPD, come già `mcat_discover`.

## Ricerca
- In `mcat-core`: raggruppa per dimensione, poi SHA-256 completo solo a parità di dimensione.
- Unisce i file in coppie di cartelle; le sottocartelle con la stessa radice formano un
  gruppo solo (es. tutta la discografia Aerosmith). I file sciolti fanno gruppo da soli.
- Una ricerca alla volta, in background, con avanzamento e annullamento. Sulla libreria
  reale una prova con 4 letture parallele ha richiesto 36 s per 70 GB.
- I risultati restano in memoria, non nel database.

## Spostamento
- Il client indica ricerca, gruppo e cartella da tenere, mai percorsi da eliminare.
  Una ricerca superata viene rifiutata.
- Subito prima di spostare, il daemon ricontrolla il contenuto di entrambi i file.
  Se uno è cambiato o manca, quel brano resta e viene segnalato.
- Resta sempre almeno una copia. Hardlink e link simbolici sono esclusi.
- Usa il cestino del desktop, da cui si può ripristinare.
- Copertine e altri file si spostano solo se identici a quelli nella cartella tenuta.
  Le cartelle rimaste vuote vengono tolte.
- Playlist e coda passano al file tenuto; poi parte una scansione incrementale.
- Un errore su un file non ferma gli altri: il risultato elenca spostati e saltati.

## Protocollo
Comandi `mcat_dupes_scan`, `mcat_dupes_cancel`, `mcat_dupes` (stato ed elenco),
`mcat_dupes_trash RICERCA GRUPPO TIENI`. Il cambio di stato arriva con `idle`.
`mcat_dupes_trash` è accettato solo da client sulla stessa macchina, perché la porta
MPD non ha autenticazione.

## GUI
Voce "Duplicates" nella sidebar, visibile solo se il daemon annuncia i comandi:
con un mpd normale non compare.

    Duplicates                              [ Find duplicates ]
    1622 identical songs · 35 GB

    Aerosmith - Complete Discography        362 songs · x GB
      (•) FROM_NAS/Aerosmith - Complete Discography
      ( ) FROM_NAS/Aerosmith - .../Aerosmith - Complete Discography
                                  [ Move other copy to trash ]

La conferma riporta numero di brani, dimensione e cartella spostata. Durante la ricerca:
avanzamento e Stop. Il gruppo si apre per vedere i singoli brani.

## CLI
`mcat dupes` cerca ed elenca; `mcat dupes --trash N [--keep CARTELLA]` mostra il
gruppo e chiede conferma.

## Scelte mie, da correggere se sbagliate
- Preselezionata la copia col percorso più corto, senza nomi di cartelle nel codice.
  Si cambia con un clic, gruppo per gruppo.
- Lo spazio si libera solo svuotando il cestino: la GUI lo scrive.

## Ordine dei lavori
1. Ricerca e raggruppamento in `mcat-core`.
2. Comandi di ricerca ed elenco nel daemon.
3. Spostamento, con playlist e coda (percorso sensibile: revisione indipendente).
4. Pagina GUI.
5. CLI.

## Verifica
Test su cartelle temporanee: copia annidata, tre copie, file cambiato dopo la ricerca,
copertina solo nella copia, playlist che punta alla copia, errore a metà.
Prova finale su una cartella usa e getta. Su `~/Music` solo ricerca: lo spostamento lo
lancia l'utente.
