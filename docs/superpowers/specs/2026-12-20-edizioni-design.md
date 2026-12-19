# Edizioni ripetute: tenere un solo album

Stato: proposta, da approvare. Non c'è ancora codice.

## Perché
Dopo la pulizia delle copie identiche restano gli stessi album in stampe diverse
(USA, Germania, Giappone). I file sono diversi, quindi la pagina Duplicates non li vede.
Richiesta dell'utente: "mi basta un album per versione, non 200".

Misura del 19 dicembre, per nome di album e artista (una stima, comprende anche i dischi
multipli): solo i Led Zeppelin occupano 13,9 GB in 122 cartelle. Ci sono 11 copie di
*II*, 11 di *IV*, 9 di *III*, 10 di *Physical Graffiti*. Tenendone una per album si
liberano circa 10 GB.

## Obiettivi
- Vedere insieme le edizioni dello stesso album, scegliere quale tenere, spostare le
  altre nel cestino. Dalla GUI e da `mcat`.

## Cosa non fa
- Non usa internet e non dipende da MusicBrainz.
- Non unisce album diversi: studio, live, raccolte e cofanetti restano separati.
- Non parte da solo, non sceglie al posto dell'utente, non cancella definitivamente.

## Strade considerate
1. Raggruppare con l'ID album di MusicBrainz: preciso, ma richiede di riconoscere prima
   117 cartelle, quasi tutte da buttare.
2. Solo il nome dell'album: semplice, ma unisce live e studio con lo stesso titolo.
3. **Proposta: confronto locale** con `mcat_core::tagger`, trattando un'edizione come il
   "disco" con cui confrontare le altre: titoli e durate, non solo il nome.

## Quando due cartelle sono lo stesso album
- Stesso artista, e stesso titolo tolte le note tra parentesi.
- I brani dell'edizione più corta si ritrovano tutti nell'altra, con titolo simile e durata
  entro 10 secondi. Altrimenti restano gruppi distinti.
- `disc1` e `disc2` della stessa edizione contano come un album solo.
- I file sono diversi: si può dire "stessi brani", non "stesso suono". Le stampe possono
  avere masterizzazioni diverse, e la pagina lo scrive.

## Quale tenere
Preselezionata la più completa (più brani), poi la qualità migliore (senza perdita prima
di MP3, poi bitrate), poi il percorso più corto. Si cambia con un clic.

Se un'edizione da togliere ha brani assenti in quella tenuta lo si segnala: *Coda* esiste
con 8 e con 12 brani, *The Song Remains The Same* con 9 e con 15.

## GUI
Seconda scheda nella pagina Duplicates.

    Duplicates     [ Identical copies ]  [ Other editions ]

    Led Zeppelin - Coda                    7 editions · 480 MB to free
      (•) 1982. Coda (Atlantic 7 82526-2.J, USA)       12 songs · MP3 320
      ( ) 1982. Coda (Swan Song 20P2-2030, Japan)       8 songs · MP3 320
      ( ) ...
                                  [ Move 6 other editions to trash ]

## Spostamento
Riusa il percorso dei doppioni: solo client locali, cestino del desktop, playlist e coda
aggiornate verso il brano corrispondente, risultato con spostati e saltati. Differenze:
- Al posto del confronto byte per byte, subito prima si ricontrolla che nessun file sia
  cambiato dalla ricerca e che l'edizione tenuta sia ancora completa.
- I brani senza corrispondente nell'edizione tenuta **non si spostano**, salvo conferma
  separata.
- Copertine e log seguono la cartella solo se non vi resta altra musica.
- Se l'edizione da tenere ha file rovinati, la scelta è sbagliata: prima si verifica che i
  suoi file si leggano fino in fondo.

## Ordine dei lavori
1. Raggruppamento in `mcat-core`, provato in sola lettura sulla libreria reale.
2. Comandi nel daemon e spostamento, con revisione indipendente.
3. Scheda nella GUI e `mcat dupes --editions`.

## Verifica
Cartelle temporanee: edizione con brani in più, live con lo stesso titolo, due dischi,
playlist che punta a un'edizione tolta, file cambiato dopo la ricerca, file rovinato in
quella tenuta. Su `~/Music` solo la ricerca: lo spostamento lo lancia l'utente.
