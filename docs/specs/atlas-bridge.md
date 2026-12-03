# Brücke `herdr atlas`

Stand: 2026-12-03 · Ticket [devops/atlas#108](https://git.pa.lit-systems.de/devops/atlas/issues/108) · Entscheidungen in [ADR-0002](https://git.pa.lit-systems.de/devops/atlas/src/branch/main/docs/adr/0002-collie-kopplung.md) · API-Schema v1 in [#107](https://git.pa.lit-systems.de/devops/atlas/issues/107#issuecomment-6270)

```mermaid
flowchart LR
  C[collie-Server<br/>herdr.sock] -- "workspace.list, pane.list,<br/>chat.user_inbox alle 3 s" --> B[herdr atlas run<br/>systemd --user]
  B -- "chat.order" --> C
  B -- "POST /api/collie/stand<br/>bei Änderung, sonst Heartbeat 30 s" --> A[Atlas /api/collie/*]
  B -- "GET /api/collie/auftraege?warte=warteMax<br/>POST …/quittung" --> A
  T[atlas-collie.env] -. "nur beim Start" .-> B
  click C "https://github.com/cellexec/collie/blob/master/docs/specs/master-chat.md" _blank
  click B "https://git.pa.lit-systems.de/devops/atlas/issues/108" _blank
  click A "https://git.pa.lit-systems.de/devops/atlas/issues/107#issuecomment-6270" _blank
  click T "https://git.pa.lit-systems.de/devops/atlas/src/branch/main/docs/adr/0002-collie-kopplung.md" _blank
```

## Befehle

| Befehl | Zweck |
| --- | --- |
| `herdr atlas run` | Brücke; läuft als [systemd-User-Unit](../../packaging/systemd/herdr-atlas.service), nicht in einem collie-Pane |
| `herdr atlas status` | prüft den Token mit `GET /api/collie/geraet` |
| `herdr atlas probe [--warte N]` | misst, wie lange ein Long-Poll durch Application Gateway und nginx hält |
| `herdr atlas stand` | gibt den Stand aus, den die Brücke schicken würde, ohne Netz |

| Option | Standard |
| --- | --- |
| `--env-file PATH` | Umgebung (`ATLAS_COLLIE_TOKEN`, `ATLAS_URL`), sonst `~/.config/secrets/work/atlas-collie.env` |
| `--root DIR` (mehrfach) | `~/git`; nur Chats darunter gehen an Atlas |
| `--master WORKSPACE` | erster Master Chat |

## Stand

| Feld | Quelle | Regel |
| --- | --- | --- |
| `children[]` | Spaces mit Rolle `child` | `id` = Space, `titel`, `status` (arbeitet, wartet, fertig, blockiert, gestoppt, unbekannt), `issue` = erster `…/issues/<n>`-Link im Auftrag, `seit` |
| `inbox[]` | `chat.user_inbox` mit `all` | `id` = `<space>-<nr>`, `art`, `titel`, `chat`, `wichtig`, `zeit`, `offen`; `text` nur bei Nachrichten und Antworten |
| `formulare[]` | Formular-Datei des Eintrags | Abschnitte `## F<n>.` werden Fragen `q<n>`, `- [ ]` werden Optionen, `>`-Zeilen fallen weg |
| Wizards | — | nur Titel, kein Text, kein Skript |
| privat | Haupt-Repo eines Worktrees, sonst `cwd` des ersten Panes | liegt es nicht unter `--root`, fehlt der Chat samt seinen Inbox-Einträgen |
| nie | — | Pfade, Transcripts, Prompts, Aufträge der Children im Klartext |

Erledigte Formulare und Wizards fallen weg. Texte kürzt die Brücke auf die Grenzen des Schemas; wird der Body größer als 500 KiB, kürzt sie die Inbox-Texte und lässt dann die ältesten Einträge weg.

## Aufträge

| Schritt | Verhalten |
| --- | --- |
| Long-Poll | `warte` = `warteMax` aus `GET /api/collie/geraet` (heute 15 s, Application Gateway bricht nach 20 s ab) |
| Zustellung | `chat.order` legt einen Inbox-Eintrag der Art `auftrag` an; der Master bekommt ihn als eigenen Prompt `[collie atlas] Auftrag #<id> von <login> über Atlas:` |
| Formular-Antwort | Text `Antwort auf Formular <id>:` und die Antwort, sonst wie ein Auftrag |
| Quittung | `zugestellt`, sobald der Eintrag in der Inbox liegt; `abgelehnt` bei unbekannter Art, leerem Text oder ohne Master |
| Wiederholung | jede ID höchstens einmal zustellen, Wiederholungen mit der gemerkten Quittung beantworten; collie selbst nimmt dieselbe ID auch nach einem Neustart der Brücke nur einmal an |

## Schutz

| Regel | Umsetzung |
| --- | --- |
| Token | nur beim Start gelesen, geht per stdin an `curl --config -`, nie in Argumente oder Logs |
| Nur ausgehend | HTTPS zu Atlas, kein Port; `http://` nur für localhost |
| Auftrag nicht nachahmbar | `chat.order` lehnt Aufrufer in einem collie-Pane ab (Prozess-ID am Socket, wie bei Children); ein Child kann nur `report` und `user` anlegen |
| Grenze | collie erkennt Panes über die Prozess-Vorfahren. Ein Prozess, der sich ganz vom Pane löst (`setsid`, Doppel-Fork), fällt nicht darunter; alle laufen unter demselben Nutzer |

## Fehler

| Antwort | Brücke |
| --- | --- |
| 401, 403 ohne `collie_aus` | hält an, Exit 3, Hinweis „neu koppeln in /einstellungen“; die Unit startet nicht neu |
| 403 `collie_aus` | wartet 5 min |
| 400, 413 | loggt, schickt denselben Stand nicht noch einmal |
| 404, 409 bei Quittung | loggt, nicht wiederholen |
| 5xx, Netz | Backoff 2 s bis 60 s |
| collie nicht erreichbar | weder Stand noch Polls, damit Atlas nach 90 s „offline“ zeigt |
