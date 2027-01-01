# Pagina web e JIT

## Avvia la pagina web

Per accedere da altri dispositivi fidati della LAN, imposta un PIN e associa il server web a un
indirizzo di rete:

```sh
ALTKEEPER_WEB_PIN='il-tuo-pin-privato' ./AltKeeper serve \
  --bind 0.0.0.0:8787 --altserver
```

Apri `http://<indirizzo-server>:8787`. Usa un nome utente qualsiasi e il PIN come password. Un
bind web non locale richiede `ALTKEEPER_WEB_PIN` (almeno quattro caratteri). Un server limitato a
loopback non richiede il PIN. Il servizio web non usa HTTPS: mantienilo su una rete fidata e non
inoltrare la porta direttamente su Internet.

La pagina ha quattro sezioni: **Apps** (prossima scadenza, raggiungibilità del telefono, app,
profili e backup), **Install** (file IPA, sorgenti, JIT), **Settings** e **Activity** (rinnovi
passati e log). Finché l'iPhone non è configurato, Apps mostra i passi che mancano. Offre anche
accesso Apple, pairing, profili dispositivo, scelta Anisette, pianificazione rinnovi e gestione dei
profili. Per password e pianificazione, vedi [Account e rinnovi](accounts-and-renewals.md).

## Installa un IPA dal computer

Il caricamento IPA dalla pagina web firma e installa il file selezionato usando l'Apple ID del
profilo dispositivo attivo. L'operazione può registrare l'iPhone e creare App ID e certificati di
sviluppo nel team Apple. Il limite di caricamento predefinito è 4 GiB; si cambia con
`ALTKEEPER_MAX_IPA_SIZE_MB` (MiB interi, fino a 65536). L'IPA viene scritto su disco man mano, non
tenuto in memoria. Un reverse proxy davanti alla pagina può avere un suo limite da alzare. Mantieni
privata la pagina e controlla il log dell'operazione.

**Enable Increased Memory Limit** aggiunge l'entitlement
`com.apple.developer.kernel.increased-memory-limit` (utile per emulatori e app che usano molta
memoria). La capability viene attivata sugli App ID dell'app presso Apple, quindi i profili scaricati
dai rinnovi successivi la mantengono. Con `ALTKEEPER_INCREASED_MEMORY_LIMIT=1` l'opzione è
selezionata di default (e applicata anche al vecchio endpoint `/api/install`).

L'opzione JIT facoltativa prova ad avviare l'app installata e ad abilitare il JIT. Se l'attivazione
fallisce, l'app resta installata e il log segnala l'errore.

## App per Apple Watch

Un IPA che contiene un'app per Watch la elenca tra le estensioni, contrassegnata **Apple Watch**.
Togli la spunta per rimuoverla prima della firma. Se la tieni, AltKeeper registra sul tuo team di
sviluppo il Watch abbinato all'iPhone e firma anche l'app Watch e le sue estensioni. Ognuna usa un
App ID (gli account gratuiti ne hanno 10).

La funzione non è ancora verificata su un Apple Watch reale. Non è verificato nemmeno che i profili
Watch rinnovati arrivino all'orologio: se l'app Watch non si apre più, reinstalla l'IPA.

## Sources

Come AltStore, la pagina può aggiungere delle sources: un URL `https://` a un JSON nel formato delle
sources di AltStore. AltKeeper elenca le app di ogni source aggiunta (l'ultima versione di ciascuna) e
**Install** scarica l'IPA sul server, lo firma con l'Apple ID attivo e lo installa con tutte le sue
estensioni. JIT e Increased Memory Limit facoltativi funzionano come per un IPA caricato.

- Le sources sono salvate per profilo dispositivo in `state/sources.json`.
- Sono accettate solo sources e download `https://` (anche dopo i redirect); l'URL dell'IPA viene
  sempre letto dalla source dal server, mai inviato dal browser.
- Sources e download non possono raggiungere indirizzi locali, di rete LAN o comunque privati
  (controllo sull'indirizzo risolto e su ogni redirect). Per una source ospitata nella tua rete con
  un certificato valido, imposta `ALTKEEPER_SOURCES_ALLOW_PRIVATE=1`.
- I download rispettano lo stesso limite di dimensione dei caricamenti (`ALTKEEPER_MAX_IPA_SIZE_MB`)
  e falliscono se per 60 secondi non arrivano dati.
- Aggiungi solo sources di cui ti fidi: l'IPA viene firmato con il tuo Apple ID.

## Requisiti e stato del JIT

Il JIT può essere richiesto dalla pagina per un'app in esecuzione, durante l'installazione IPA
supportata o da una richiesta AltStore. Servono Modalità sviluppatore attiva e un'immagine
Developer Disk Image compatibile già montata sull'iPhone. AltKeeper non monta automaticamente
l'immagine. L'attivazione JIT non è ancora stata verificata completamente su un dispositivo reale.

L'API HTTP è specifica di AltKeeper. Non implementa il protocollo Husk/StikJIT: i client devono
integrare esplicitamente l'API di AltKeeper.

## API per client compatibili

URL base: `http://<indirizzo-server>:8787`. Se è impostato un PIN, usa l'autenticazione HTTP Basic
(nome utente qualsiasi, PIN come password). Le richieste POST devono contenere
`X-Requested-With: altkeeper`. I lavori partono in background: avvia un lavoro e interroga
`/api/state` finché `job.running` diventa `false`.

Prima carica l'elenco dei processi attualmente in esecuzione:

```sh
export ALTKEEPER_URL='http://192.168.1.20:8787'
export ALTKEEPER_WEB_PIN='il-tuo-pin'
curl -fsS -u "altkeeper:$ALTKEEPER_WEB_PIN" \
  -H 'X-Requested-With: altkeeper' -H 'Content-Type: application/json' \
  -d '{}' "$ALTKEEPER_URL/api/jit/apps"
while :; do
  state=$(curl -fsS -u "altkeeper:$ALTKEEPER_WEB_PIN" \
    "$ALTKEEPER_URL/api/state") || exit 1
  printf '%s\n' "$state" | jq '{job, jit_apps}' || exit 1
  running=$(printf '%s\n' "$state" | jq -er '.job.running | tostring') || exit 1
  [ "$running" = false ] && break
  sleep 1
done
```

Quando il lavoro è terminato, usa un PID presente nell'elenco `jit_apps` restituito:

```sh
curl -fsS -u "altkeeper:$ALTKEEPER_WEB_PIN" \
  -H 'X-Requested-With: altkeeper' -H 'Content-Type: application/json' \
  -d '{"pid":1234}' "$ALTKEEPER_URL/api/jit/enable"
curl -fsS -u "altkeeper:$ALTKEEPER_WEB_PIN" \
  "$ALTKEEPER_URL/api/state" | jq '.job'
```

Aggiorna l'elenco prima di abilitare il JIT. AltKeeper accetta solo un PID dell'elenco caricato più
di recente e verifica che il processo sia ancora un'app in esecuzione. Per un profilo diverso da
quello predefinito, aggiungi `X-AltKeeper-Device: <profile-id>` a ogni richiesta. Non esporre mai
l'API su Internet.
