# mcat-gui — convenzioni UI

Regole per tutto il codice di `crates/mcat-gui`. Spunti presi da FigCraft
(egui + eframe/wgpu, `crates/ui-egui`) e dai crate di theming egui
(egui-elegance, egui_styled), adattati a un player musicale.

## Stato e azioni

- La UI non parla mai direttamente con MPD. I pannelli leggono uno snapshot
  (`Model`: status, canzone corrente, coda, playlist, output, album) e fanno
  cambiamenti solo con `app.dispatch(Action::…)`. Il thread MPD esegue l'azione,
  aggiorna il modello e chiama `request_repaint()`.
- Le azioni non aprono dialoghi: se serve conferma (es. eliminare una playlist)
  è la UI a chiederla prima del dispatch.
- Il codice della UI non deve mai andare in panic; errori di rete/MPD diventano
  un toast o il banner "Disconnesso — riprovo".

## Tema

- Colori, dimensioni, raggi, spaziature e font vengono **solo** da `theme.rs`
  (token). Nessun `Color32::from_rgb` nei widget.
- L'accento è uno solo; hover/pressed/disabled sono derivati da lui, così si
  cambia in un punto.
- Contrasto (WCAG AA): testo ≥ 4.5:1 sullo sfondo, controlli e icone ≥ 3:1.
  Il colore non è mai l'unico segnale (brano in riproduzione = accento **e**
  icona).

## Icone

- Lucide (ISC), font `assets/fonts/lucide.ttf`; i codepoint stanno solo in
  `theme::icons`.
- Le icone nei pulsanti passano tutte dallo stesso widget, che le centra sul
  riquadro del glifo e non sulla linea di base del testo.

## Widget

- Widget foglia (`PlayButton`, `CoverImage`, `TrackRow`, `Slider` del player)
  implementano `egui::Widget` e si usano con `ui.add(…)`.
- Contenitori (`Card`, `Section`, `Sidebar`) prendono una closure:
  `.show(ui, |ui| …) -> InnerResponse<R>`.
- Lo stile di un widget va in un `ui.scope` suo: mai modificare
  `ui.visuals_mut()` in modo che tocchi i widget accanto.
- Overlay (menu output, dialog playlist, toast) vivono a livello di `Context`.
- Menu a comparsa: `egui::Popup::menu` agganciato a un `IconButton`, voci con
  `menu_item` (icona Lucide o spazio vuoto, così le etichette restano allineate).
- Drag & drop su liste virtualizzate: lo stato del trascinamento sta in `App`,
  non nella risposta della riga (una riga può uscire dall'area visibile durante
  lo scroll automatico); il rilascio si legge dall'input del puntatore.

## Coda e contesto

- MPD ha una sola coda. La GUI ricorda da dove è partita la riproduzione
  (album o playlist) come contesto: gli `Id` dei brani caricati, salvati in
  `$XDG_STATE_HOME/music-cat/gui-state.json` (`MCAT_GUI_STATE_DIR` per
  cambiarlo) insieme ai brani aggiunti a mano ("Add to queue") e allo stato del
  pannello. A ogni aggiornamento della coda il contesto che non coincide più
  (esclusi i brani manuali) viene scartato: la barra mostra "Playing from Queue".
- "Add to queue" inserisce dopo il brano corrente e dopo i brani manuali ancora
  in attesa; "Play" su un album/playlist sostituisce la coda e reinserisce i
  brani manuali dopo il nuovo primo brano.

## Liste e immagini

- Liste lunghe (brani, coda, playlist da 500+ voci): `ScrollArea::show_rows`,
  si disegnano solo le righe visibili.
- Griglia album: numero di colonne calcolato dalla larghezza, righe
  virtualizzate allo stesso modo.
- Copertine: decodifica e ridimensionamento fuori dal thread UI, cache su disco
  (`~/.cache/music-cat/covers`) e cache LRU di `TextureHandle` in memoria.
  Prima che arrivi l'immagine si mostra un placeholder del colore della card,
  poi una breve dissolvenza.

## Movimento

- Animazioni brevi (120–180 ms) con `ctx.animate_bool_with_time` /
  `animate_value_with_time`: hover delle card, comparsa del pulsante play,
  apertura della coda. Niente animazioni continue a vuoto: si ridisegna solo
  mentre qualcosa si muove o mentre la musica suona (avanzamento).
- Unica animazione continua: l'equalizzatore a 3 barre sul brano in
  riproduzione (fermo in pausa), ridisegnato solo mentre suona.
- Preferenza "riduci animazioni" che porta tutte le durate a zero.

## Tastiera e accessibilità

- Spazio = play/pausa, frecce = seek/volume, Ctrl+F = cerca, F6 = passa tra
  barra laterale, contenuto e player.
- La navigazione da tastiera sposta il focus di egui (`request_focus`), non solo
  un'evidenziazione disegnata.
- eframe con la feature `accesskit` attiva (screen reader).

## Ordine di lavoro

Ogni passo si chiude con lo screenshot della finestra reale sul desktop
dell'utente, non solo con i test.
