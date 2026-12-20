# Release precompilate per Linux, Windows e Mac

Richiesta dell'utente (20 dicembre 2026): binari pronti e facili da installare, prima di
lavorare su Spotify e sulla scrittura dei tag. Windows lo prova l'utente, il Mac un amico.

## Deciso dall'utente
- Tutti e tre i sistemi. Su Mac firma ad hoc (senza, non parte); nessuna notarizzazione.
- Si deve poter capire quale daemon gira e quale versione è installata.
- Nel programma: versione, commit (SHA) e data di compilazione.
- Si riusa quanto già fatto in mail-cat (`service`) e cie-cli (`cargo-packager`, `.dmg`).

## Versione e stato
- Crate `mcat-version` con un `build.rs`, usato da daemon, GUI e CLI:
  `0.1.0 (ee51bc8, built 2026-12-20 12:34 UTC)`, con `-dirty` se ci sono modifiche non
  registrate. Fuori da git resta la sola versione.
- `--version` su `mcatd` e `mcat`.
- Comando MPD `mcat_version`, solo client locali: versione, commit, data, eseguibile,
  PID, tempo di attività, file di configurazione.
- `mcat status`: programma, daemon in esecuzione, daemon installato nel servizio. Avvisa
  se quello che gira non è quello installato. Nella GUI un riquadro "About" con gli
  stessi dati.

## Servizio
`mcatd service install|uninstall|start|stop|status`, ripreso da mail-cat: systemd utente,
LaunchAgent, attività pianificata di Windows. Sempre per l'utente, mai da amministratore.
Al primo avvio la GUI lo registra e lo fa partire, se non trova un daemon. Se sulla porta
risponde già un altro server MPD non tocca nulla.

## Da adattare
- Cestino: `gio` esiste solo su Linux.
- Stato della GUI: `state_dir()` non esiste su Windows e Mac.
- Configurazione: senza `config.toml` usare la cartella Musica dell'utente.
- Windows: il daemon non deve aprire una finestra del terminale.

## Pacchetti
| Sistema | Formato |
|---|---|
| Linux x86_64 e arm64 | `.tar.gz` con script di installazione, `.deb` |
| Mac Apple Silicon | `.dmg` firmato ad hoc |
| Windows | installer NSIS per utente, senza amministratore |

Un tag `v*` compila tutto e prepara una bozza, che l'utente pubblica. `.rpm`, AUR e Mac
Intel vengono dopo, se servono. Ogni pacchetto contiene GUI, daemon e CLI.

## Ordine
1. CI sui tre sistemi e correzione di ciò che non compila.
2. Versione e `mcat status`.
3. Servizio e primo avvio.
4. Icona e pacchetti.
5. Script di release, istruzioni, prove su Windows e Mac veri, `v0.1.0`.
