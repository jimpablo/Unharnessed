# Contre-audit du REPL après les correctifs A1–D4

**18 décembre 2026 — ne pas livrer en l’état.** Deux cas différents de `stop_cell` redémarrent le kernel alors que la cellule visée coopère. Une reprise peut recycler un numéro déjà affiché. Et l’archive CLI construite avec l’index actuel démarre l’agent mais pas le REPL. **Les 94 contrôles existants passent** : aucun ne couvre ces trois problèmes.

Relecture de l’arbre de travail `vscode`, `468387e37c33dcb8b5ddddc6a5ed9479f7d25f54` + modifications locales, fichiers non suivis inclus. Référence : [Prime Agent `cd41100`](https://github.com/PrimeIntellect-ai/prime-agent/tree/cd41100ea24e857cbb1e127fca04776c1f7a8044), `upstream/main` vérifié par `git ls-remote`. Par rapport à `e529ddb` utilisé dans [le premier audit](AUDIT-REPL.md), `repl.py` de Prime est identique, mais son hôte Rust et son pont bash ont évolué. Hors périmètre : sous-agents, factory, `file_guard`, shells persistants, `host_request_sync`.

**Méthode.** Vrai CLI et ACP Unharnessed, fournisseur simulé, vrais kernels ; les deux runtimes Python ont aussi été exécutés directement sur le même interpréteur. La comparaison de l’hôte Rust de Prime est une lecture de sources, pas une exécution de son CLI. Pas de modification du code, de l’index Git ou des tests existants. Les noms entre parenthèses sont les sondes de l’annexe.

## Bloquants

### R1 · P0 · Mauvais diagnostic de la boucle, redémarrage destructeur (A1)

**Deux reproductions sur deux pour chaque variante**, y compris avec un nouveau HOME. L’appel censé arrêter A rapporte `Cell 2 ignored its interrupt`, `kernelRestarted: true`, `KernelShutdown` pour B et `after stop LOST`. La variable `sentinel` avait été définie avant l’attente. Sans le retrait décidé par Rust, les traces du protocole montrent A qui finit en `KeyboardInterrupt` et B en `ok` dans les deux cas.

1. **Lieu de définition ≠ propriétaire** (`cbowners`). A définit `slow()` puis attend `asyncio.sleep(18)`. B appelle `loop.call_soon(slow)` et attend ; `slow()` bloque 6,5 s. A et B ont chacune `timeout=1`. Pendant le callback de B, `stop_cell=2`. Le protocole montre `stdout.id=B` mais **`loop.id=A`, `cancel_pending=[A]`** après 3,1 s. Hors tâche asyncio, [repl.py:428–451](unharnessed-runtime/src/rlm/repl.py#L428) déduit le propriétaire du fichier `<cell-N>` de la fonction. [manager/mod.rs:734–768](crates/uh-core/src/kernel/manager/mod.rs#L734) privilégie cette attribution sur l’annulation encore en attente, puis détruit le kernel.
2. **Boucle invisible ≠ boucle libre** (`cbgather`). A attend `asyncio.gather(asyncio.sleep(17))`. B programme `loop.call_soon(time.sleep, 6.5)` : aucun cadre `<cell-N>` dans cette fonction native. Le diagnostic donne **`loop=null`, `cancel_pending=[]`**. `_cancel_undelivered` [repl.py:454–470](unharnessed-runtime/src/rlm/repl.py#L454) ne suit pas le `Future` agrégateur de `gather` ; l’annulation n’a pas encore pu revenir jusqu’à A. Avec `sleep` seul, même callback natif, le runtime rapporte bien `cancel_pending=[A]` (témoin `owners/native.out`).

**À corriger** : distinguer propriétaire confirmé, hypothèse et inconnu. Ne jamais retirer sur une hypothèse, un cancel en attente ou un diagnostic absent. Exiger une preuve de progression de la boucle et de livraison à la cible, pas seulement l’absence de `_must_cancel`. Rendre `Blocked` sans exécuter le code suivant quand on ne sait pas. Garder le cas positif du vrai réfractaire (`respawn`) et l’arrêt du propre callback de la cible (`slowcb`).

### R2 · Bloquant pour le paquet actuel, pas un défaut après ajout des fichiers (`packaged`, `pack-control`)

[repl.py:38](unharnessed-runtime/src/rlm/repl.py#L38) importe `rlm.outputs`. Le [packager CLI](scripts/unharnessed-package.sh#L80) et [celui du VSIX](vscode/scripts/package.mjs#L61) utilisent `git ls-files`. `outputs.py` est **non suivi**. L’archive CLI macOS arm64 a été construite, extraite et exécutée avec un HOME vierge : `ModuleNotFoundError: No module named 'rlm.outputs'`, `toolResult.isError=true` malgré un CLI sortant à 0. En ajoutant uniquement `outputs.py` dans **la copie extraite**, nouvelle exécution : `BUNDLE OutputLog`. Le VSIX n’a pas été construit.

Inclure à l’intégration `unharnessed-runtime/src/rlm/outputs.py`, `crates/uh-core/src/{kernel/cell_wake.rs,tools/ipython_view.rs}` et les deux nouvelles suites `scripts/unharnessed-{cells,runtime}-e2e.py`. Vérifier une cellule depuis l’archive, pas seulement depuis le checkout. Ne pas ajouter indistinctement les autres modifications locales.

## Défauts reproductibles à corriger

### R3 · P1 · Des numéros déjà montrés reviennent après reprise (D1, `idreuse`)

**2/2, même session sauvegardée sur trois processus.** Premier processus : cellule 2, fermeture normale, snapshot. Deuxième : `--resume`, cellule 4 puis erreur en 5 avec pointeur **`_out[5].error`** ; la cellule suivante appelle `os._exit(7)` dans le kernel jetable avant le prochain snapshot. Troisième : `--resume` du même JSONL, cellules **4, 5, 6**. Le JSONL contient `[2, 4, 5, null, 4, 5, 6]` pour les résultats d’outil. Le numéro 5 désigne à présent une réussite différente. Ce ne sont pas seulement les numéros du processus mort jamais annoncés au modèle.

[provisioner.rs:215–230](crates/uh-core/src/kernel/provisioner.rs#L215) initialise `cell_base` à 0 ; [repl.py:1573–1582](unharnessed-runtime/src/rlm/repl.py#L1573) reprend le compteur du dernier snapshot disponible. Conserver par session un maximum durable des numéros publiés, indépendant des snapshots, et l’amorcer à la reprise depuis les événements persistés (résultats, détachements et réveils). Ne pas restaurer le contenu de `_out` pour autant. Attendu : aucun numéro exposé en double, même avec un snapshot ancien ou absent.

### R4 · P1 · L’arrêt peut encore toucher un tiers (A2)

- **Livraison répétée** (`latecancel`). A reçoit son interruption, entre dans `finally`, puis B bloque. Suivre le conseil de l’outil et demander `stop_cell=3` interrompt de nouveau A : `A:cleanup start`, `A:second cancellation`, jamais `A:cleanup done`. [repl.py:722–740](unharnessed-runtime/src/rlm/repl.py#L722) reparcourt toutes les cibles au signal suivant ; [ligne 834](unharnessed-runtime/src/rlm/repl.py#L834) ne les retire qu’en fin de requête. Distinguer une livraison consommée d’une nouvelle demande explicite ; ne pas effacer un signal arrivé simultanément. Variante directe `pair.py` : même effet sans longue temporisation et aussi chez Prime.
- **Contexte explicite vide** (`emptyctx`). B attend `asyncio.create_task(other(), context=contextvars.Context())`. `stop_cell=2` pour A donne `KeyboardInterrupt` à **A et B**. La [fabrique de tâches](unharnessed-runtime/src/rlm/repl.py#L473) perd le créateur quand le contexte passé est vide, puis le [handler](unharnessed-runtime/src/rlm/repl.py#L748) considère l’enfant comme orphelin. Garder la propriété de la tâche indépendamment des variables de contexte que l’utilisateur choisit de propager. Même défaut chez Prime ; témoin avec contexte normal : seul Unharnessed épargne B.
- **À distinguer** (`crossawait`) : si A et B attendent volontairement la même `Task`, l’annulation de B se propage à la tâche commune, donc à A. C’est la sémantique normale d’asyncio sans `asyncio.shield`, pas une mauvaise cible SIGINT. La documenter plutôt que protéger implicitement toutes les attentes.

### R5 · P1 · `session/cancel` actif laisse une cellule antérieure réveiller l’agent (A5, `acpcancel`)

Tour 1 : A détachée, réponse `first`. Tour 2 : B tourne, notification `session/cancel`, réponse ACP `stopReason=cancelled`. Ensuite le journal enregistre **`[Cell 2 ended in the background after 5.0 s] AAA_DONE`** et une réponse `second` sans nouveau prompt utilisateur. L’annulation au repos testée dans la suite passe bien. La [branche active](crates/uh-daemon/src/acp/mod.rs#L549) n’arrête que le tour courant ; le signal de ce tour ne cible pas A. Prime [interrompt aussi les exécutions utilisateur](https://github.com/PrimeIntellect-ai/prime-agent/blob/cd41100ea24e857cbb1e127fca04776c1f7a8044/crates/pa-daemon/src/agent_engine/session_engine_impl.rs#L1640) lors d’un abort actif.

Décider explicitement du contrat. Pour la parité, annuler aussi les cellules détachées préexistantes, sans double signal, sans toucher les requêtes internes et sans réveil spontané. Distinguer la consultation de leur rapport au prochain `ipython`.

### R6 · P1 · Les E/S brutes après détachement disparaissent (C1)

- `fdwake` : `os.write(1, …)` avant détachement, puis `os.write(1, …)`, `os.write(2, …)` et `print('TAGGED')` après. Le réveil contient `RAW_BEFORE` et `TAGGED`, **ni `RAW_AFTER` ni `RAW_ERR`**. `fdcontrol` : mêmes écritures pendant une autre cellule attachée, les trois chaînes brutes arrivent, bien étiquetées « unattributed ».
- `fdlater` : en ACP avec sauvegarde, après 6 s, ni le réveil dans le JSONL, ni l’appel suivant ne contiennent `RAW_AFTER`. Ne pas confondre l’entrée `rawInput` avec la sortie. Ces flux sans propriétaire ne sont légitimement pas dans `_out`.
- [events.rs:202–238](crates/uh-core/src/kernel/manager/events.rs#L202) met ces octets en attente faute de cellule attachée. [requests.rs:491–499](crates/uh-core/src/kernel/manager/requests.rs#L491) permet à **toute** requête, même un snapshot interne, de les prendre ; le réveil ne vide pas ce tampon. Prime [utilise la dernière exécution active](https://github.com/PrimeIntellect-ai/prime-agent/blob/cd41100ea24e857cbb1e127fca04776c1f7a8044/crates/pa-core/src/kernel/manager/events.rs#L273), même détachée. Préférer un bloc non attribué consommé une seule fois par un résultat visible ou un réveil. Aucun travail interne ne doit le consommer.

### R7 · P1 · Mémoire externe incomplète ou annoncée à tort (C1)

- **Exception chaînée** (`errorchain`). Deux messages de 720 000 caractères chacun, soit moins de 4 Mi caractères au total. Lecture de `_out[2].error` : `720322 False False True True {}` (longueur, témoins début/fin A, début/fin B, pertes). La cause A manque sans perte signalée. Avec une cause de 1,1 M suivie d’une petite exception, il ne reste que 306 caractères. [repl.py:882–927](unharnessed-runtime/src/rlm/repl.py#L882) tronque l’agrégat ; [1067–1076](unharnessed-runtime/src/rlm/repl.py#L1067) ne reconstruit le journal que si le marqueur de troncature **individuelle** y survit. Formater la trace une fois, écrire la version complète dans le journal borné, puis plafonner le transport indépendamment.
- **Résultat partiel** (`largepartial`). Après `print('BEGIN'+'a'*5000000+'END')` puis une attente, le premier rendu promet `4,970,325 characters omitted; read them from _out[2].stdout`. Pendant que la cellule tourne, `_out[2].dropped == {'stdout': 805705}` ; sa fin ne rapporte plus que `AFTER`. [manager/mod.rs:209–235](crates/uh-core/src/kernel/manager/mod.rs#L209) suppose zéro perte avant `done`. Donner les pertes dans `cells` ou ne promettre que la partie encore disponible quand on ne sait pas. Respecter aussi l’éviction totale du journal.

### R8 · P1 · L’admission à 5 s ne couvre pas un callback natif (A3, `cbnative`)

B programme `loop.call_soon(time.sleep, 8)`. La suivante attend avec `timeout=6`, revient `has not started after 6.0 s`, puis **s’exécute après 7 s** (`LATE EXECUTED`). Ce n’est pas une exécution après un refus explicite : c’est l’absence du refus prévu. [repl.py:334–338 et 379–384](unharnessed-runtime/src/rlm/repl.py#L334) ne voient aucun cadre Python de cellule. Prime a la même lacune en protocole direct. Mesurer l’absence de progression pour une requête éligible, sans assimiler une opération de maintenance à du code utilisateur. Un refus doit rester définitif.

## Écarts et limites à ne pas confondre avec les blocages

| Cas | Observation vérifiée et décision conseillée |
|---|---|
| Budget global (B1) | `stopbudget` : **30 015** caractères, `respawn` : **30 109**. Les sorties de cellules sont bien plafonnées en lot ; [ipython.rs:1075–1081](crates/uh-core/src/tools/ipython.rs#L1075) préfixe ensuite la note de stop. `wakebudget` : 30 000 avant les balises ajoutées par [messages.rs:403–412](crates/uh-core/src/session_engine/messages.rs#L403). Si le contrat porte sur le texte final, réserver aussi ces caractères. Ce n’est plus l’ancien triplement du budget. |
| Annulation lente | `cleanups` : `finally: await asyncio.sleep(3.9)` produit `cleanup start`, puis redémarrage après les 3 s de grâce, sans `cleanup done`. Limite déjà annoncée ; « a ignoré son interruption » n’est pas établi. Différencier délai dépassé et refus avéré. |
| Nouveau chez Prime | [Détecteur de polling](https://github.com/PrimeIntellect-ai/prime-agent/blob/cd41100ea24e857cbb1e127fca04776c1f7a8044/crates/pa-core/src/tools/busy_wait.rs#L24) et [fin du tour](https://github.com/PrimeIntellect-ai/prime-agent/blob/cd41100ea24e857cbb1e127fca04776c1f7a8044/crates/pa-core/src/tools/ipython.rs#L565) : avertissement à 4, fin du tour à 6 dans le scénario de polling. Chez nous, `spin` exécute les 7 `print('idle-a')` et `AFTER SEVEN` pendant le travail de fond. Intéressant pour économiser les tours, à condition de préserver les inspections utiles et le réveil. |
| Flux avant la fin (B4) | `acpstream` : deux `print` séparés de 2,5 s, première mise à jour contenant du texte seulement à `completed`, les deux textes à la fois. [runtime_wiring.rs:205–224](crates/uh-core/src/session_engine/runtime_wiring.rs#L205) ne transmet pas `options.on_stream`, contrairement à [Prime](https://github.com/PrimeIntellect-ai/prime-agent/blob/cd41100ea24e857cbb1e127fca04776c1f7a8044/crates/pa-core/src/session_engine/runtime_wiring.rs#L490). Si souhaité, streamer vers l’interface seulement, sans gonfler le contexte. |
| Réglages | Par appel, `timeout=0` → 1 s, absent → 60 s, `181` → 180 s (`min`, `normal`, `max`, longues attentes rejouées). [Prime](https://github.com/PrimeIntellect-ai/prime-agent/blob/cd41100ea24e857cbb1e127fca04776c1f7a8044/crates/pa-core/src/settings/manager.rs#L678) permet en plus de configurer le défaut avec `pythonCellTimeoutMs` ; [ici il est fixe](crates/uh-core/src/tools/ipython.rs#L1062). `stop_cell` numérique local plutôt qu’UUID Prime : différence volontaire et utile, pas un manque. |
| Pont `await bash()` | Différence de contrat, pas un défaut du REPL. [Prime](https://github.com/PrimeIntellect-ai/prime-agent/blob/cd41100ea24e857cbb1e127fca04776c1f7a8044/prime-agent-runtime/src/rlm/bash.py#L1360) peut rendre un `BashSnapshot` intermédiaire (30 s au calme si notifications câblées, seuil adaptatif). Le nouveau `awaitedSnapshot` suit et annule ce cas en particulier. [Ici](unharnessed-runtime/src/rlm/bash.py#L973) `await` donne un `BashResult` final ; c’est la cellule qui se détache. Ne pas copier le marqueur seul, ni casser les cellules lisant immédiatement le résultat. |

## Acquis à conserver

Comparaison directe des deux processus `python -m rlm.repl` avec CPython 3.13.9 et le même dill (`primepair.log`, `unharnessedpair.log`). Les verrous sont testés depuis **un autre thread** après changement de processus.

| Sonde | Prime `cd41100` | Unharnessed |
|---|---|---|
| `child` : arrêt de A pendant une sous-tâche ordinaire de B | A et B interrompues | A interrompue, B réussit |
| `tails` : sentinelle finale après 1 140 000 `X` dans un `repr` | absente du protocole | présente dans `done.result_tail` |
| `locks` : fichier enregistré en `w` | intact, handle fermé | intact, handle fermé |
| `locks` : `RLock` détenu deux fois puis `RLock` libre | acquisition `False`, `False` | acquisition `True`, `True` |
| `emptyctx`, `latecancel`, `cbnative` | défauts reproduits | mêmes défauts reproduits |

Les quatre suites existantes valident notamment l’exécution coopérative, le steering, le réveil avec images, l’annulation au repos, la protection des trames, la restauration et le journal nominal. **B3** : le compteur de fins dues est bien présent ; aucune perte de fin observée, pas de reproduction déterministe de l’ancienne course. Ne pas confondre avec R6, où la fin arrive mais sans certains octets. Exécution macOS arm64 uniquement ; pas d’essai Windows ou Linux.

**Ordre proposé :** sécuriser l’intégration des fichiers ; R1/R4 (ciblage et retrait), R3 (identité durable), R5/R6 (annulation et livraison), R7/R8 (journal et admission), puis les écarts de confort. Ajouter ces scénarios aux E2E sans modifier les attentes actuelles pour les faire passer.

## Preuves et rejeu

- Binaire debug SHA-256 `cd267cfd57529422562bdda2389b5bb2cc2a7aecba40d219d163e3b4719339e9`. **26/26 cells + 14/14 wakes + 15/15 kernel-restore + 39/39 runtime = 94/94**. Les trois premières suites emploient le binaire ; la dernière pilote directement le vrai processus Python.
- Traces locales : `/var/folders/j8/r3xg71dn0v3ch77_ptxd76r40000gn/T/repl-contre-audit-no0boc72/`. Pour chaque lancement : `.cmd`, `.log`, dossiers des `.out` CLI, ACP ou protocole ; `owners/` pour le diagnostic avant/après, `confirm/` pour les répétitions, `dist/` pour l’archive CLI non corrigée, `bundle.log` pour la comparaison. Les HOME et venv jetables ont été supprimés. Les pilotes ci-dessous permettent un rejeu hors du dossier temporaire.
- Depuis la racine du dépôt, en bash. Utiliser **un nouveau dossier** pour chaque campagne. Le fournisseur simulé n’envoie pas de requêtes à un modèle. Les sondes complémentaires impriment les observations : un code de sortie 0 n’implique pas que le comportement observé soit juste.

```bash
set -eu
D=$(mktemp -d); echo "$D"
unset UNHARNESSED_KERNEL_PYTHON UNHARNESSED_PACKAGE_DIR
cargo build --offline --locked -p uh-cli --bin unharnessed
export UNHARNESSED_BIN="$PWD/target/debug/unharnessed"
PY="$PWD/unharnessed-runtime/.venv/bin/python"
for s in cells wakes kernel-restore; do
  python3 "scripts/unharnessed-$s-e2e.py" "$D/$s" >"$D/$s.log" 2>&1
done
UNHARNESSED_KERNEL_PYTHON="$PY" python3 scripts/unharnessed-runtime-e2e.py "$D/runtime" >"$D/runtime.log" 2>&1

# Extraire les trois pilotes de cette annexe, sans modifier les scripts du dépôt.
python3 - "$D" <<'PY'
import sys
from pathlib import Path
text = Path('CONTRE-AUDIT-REPL.md').read_text()
for name in ('vnew.py', 'deep.py', 'pair.py'):
    code = text.split('```python\n# ' + name + '\n', 1)[1].split('\n```', 1)[0]
    (Path(sys.argv[1]) / name).write_text(code + '\n')
PY
# Retirer normal/max pour éviter les deux attentes de 60 et 180 s.
for c in cbowners cbgather idreuse emptyctx latecancel cbnative slowcb cleanups crossawait acpcancel \
         fdwake fdcontrol fdlater largepartial errorchain stopbudget respawn wakebudget \
         spin acpstream min normal max; do
  python3 -u "$D/vnew.py" "$c" >"$D/$c.log" 2>&1
  cat "$D/$c.log"
done
UNHARNESSED_KERNEL_PYTHON="$PY" python3 -u "$D/deep.py" owners >"$D/owners.log" 2>&1

# Comparaison des runtimes ; ne modifie pas les refs du dépôt local.
ref=cd41100ea24e857cbb1e127fca04776c1f7a8044
git init --bare -q "$D/prime.git"
git --git-dir="$D/prime.git" fetch --depth 1 --no-tags https://github.com/PrimeIntellect-ai/prime-agent.git "$ref"
mkdir -p "$D/prime-rt"
git --git-dir="$D/prime.git" archive "$ref:prime-agent-runtime/src" rlm | tar xf - -C "$D/prime-rt"
for c in prime unharnessed; do
  UNHARNESSED_KERNEL_PYTHON="$PY" python3 -u "$D/pair.py" "$c" >"$D/${c}pair.log" 2>&1
  cat "$D/${c}pair.log"
done

# Paquet CLI, macOS arm64 ; le contrôle n’ajoute le fichier que dans la copie extraite.
sh scripts/unharnessed-package.sh darwin-arm64 "$D/dist"
tar xzf "$D/dist/unharnessed-darwin-arm64.tar.gz" -C "$D/dist"
app="$D/dist/unharnessed"
UNHARNESSED_BIN="$app/unharnessed" UNHARNESSED_PACKAGE_DIR="$app" python3 -u "$D/vnew.py" packaged
cp unharnessed-runtime/src/rlm/outputs.py "$app/unharnessed-runtime/src/rlm/"
UNHARNESSED_BIN="$app/unharnessed" UNHARNESSED_PACKAGE_DIR="$app" python3 -u "$D/vnew.py" pack-control
```

<details>
<summary>Pilotes autonomes de la contre-vérification (CLI/ACP, protocole, comparaison Prime)</summary>

```python
# vnew.py
import sys, os, json
from pathlib import Path

case = sys.argv[1]
which = "runtime" if case in {"snaps", "child", "intr", "reuse", "state"} else "cells"
sys.argv[1:] = [str(Path(sys.argv[0]).resolve().parent / case)]
src = Path("scripts") / ("unharnessed-" + which + "-e2e.py")
__file__ = str(src.resolve())
exec(src.read_text().split({"cells": "# 1. A long output", "runtime": "def scenario("}[which])[0])


def one(label, *calls):
    responses = list(calls) + ["done"] + ["awake"] * 6
    rc, sec, events = run_print(label, responses, ARGS + ["run"])
    print(label, "rc", rc, "time", round(sec, 2))
    for m in messages(events):
        if m.get("role") not in ("toolResult", "custom") and not m.get("customType"):
            continue
        d = m.get("details") or {}
        text = text_of(m)
        blocks = m["content"]
        print(
            " ",
            m.get("customType", m.get("role")),
            d.get("cell"),
            d.get("status"),
            "reset=",
            d.get("kernelRestarted"),
            "len=",
            len(text),
            [b.get("type") for b in blocks] if isinstance(blocks, list) else "-",
            repr(text if len(text) < 900 else text[:75] + " ... " + text[-150:]),
        )



# callback defined by A but scheduled by B; a mistaken owner can cause a restart
if case == 'cbowners':
    one(case,
        call("import asyncio,time\nsentinel='present'\ndef slow():\n    print('B:begin')\n    time.sleep(6.5)\n    print('B:end')\nawait asyncio.sleep(18)",timeout=1),
        call("asyncio.get_running_loop().call_soon(slow)\nawait asyncio.sleep(0.1)\nprint('B:fine')",timeout=1),
        call("print('after stop',globals().get('sentinel','LOST'))",stop_cell=2),
        call("print('check',globals().get('sentinel','LOST'))"))
# blocking call implemented in C only, no cell frame
if case == 'cbnative':
    one(case,
        call("import asyncio,time\nasyncio.get_running_loop().call_soon(time.sleep,8)\nawait asyncio.sleep(0.2)\nprint('B:fine')",timeout=1),
        call("late=True\nprint('LATE EXECUTED')",timeout=6),
        call("print('check',globals().get('late',False))"))
# A at await gather under a native callback
if case == 'cbgather':
    one(case,
        call("import asyncio,time\nsentinel=1\nawait asyncio.gather(asyncio.sleep(17))",timeout=1),
        call("asyncio.get_running_loop().call_soon(time.sleep,6.5)\nawait asyncio.sleep(0.2)\nprint('B:fine')",timeout=1),
        call("print('after stop',globals().get('sentinel','LOST'))",stop_cell=2),
        call("print('check',globals().get('sentinel','LOST'))"))
# read a future from a second cell
if case == 'crossawait':
    one(case,
        call("import asyncio\nwork=asyncio.create_task(asyncio.sleep(3.5,result='OK'))\nprint('producer',await work)",timeout=1),
        call("print('consumer',await work)",timeout=1),
        call("print('work cancelled?',work.cancelled(),_out[2].status)",stop_cell=3),
        call("await asyncio.sleep(2)\nprint('producer',_out[2].status,repr(_out[2].error))"))
if case == 'largepartial':
    one(case,
        call("import asyncio\nprint('BEGIN'+'a'*5000000+'END')\nawait asyncio.sleep(2.2)\nprint('AFTER')",timeout=1),
        call("print(_out[2].status, _out[2].dropped,len(_out[2].stdout))\nawait asyncio.sleep(1.7)"))
if case == 'stopbudget':
    one(case,
        call("import asyncio\nawait asyncio.sleep(11)",timeout=1),
        call("print('ABC'*75000+'--a')",stop_cell=2))
if case == 'spin':
    one(case, call("import asyncio\nawait asyncio.sleep(2.7)",timeout=1),
        *[call("print('idle-a')") for _ in range(7)],call("print('AFTER SEVEN')"))

if case == 'errorchain':
    one(case,
        call("try:\n    raise ValueError('START_A'+'A'*720000+'END_A')\nexcept Exception as exc:\n    raise RuntimeError('START_B'+'B'*720000+'END_B') from exc"),
        call("s=_out[-1].error\nprint(len(s),'START_A' in s,'END_A' in s,'START_B' in s,'END_B' in s,_out[-1].dropped)"),
        call("def fail():\n    raise ValueError('X'*1100000+'END_PRIMARY')\ntry:\n    fail()\nexcept Exception as e:\n    raise LookupError('FINAL MESSAGE') from e"),
        call("print(len(_out[-1].error),'END_PRIMARY' in _out[-1].error, _out[-1].error[:80])"))
if case == 'idreuse':
    sessions=WORK/'sessions'
    args=['--mode','json','--session-dir',str(sessions)]
    for i,calls in enumerate((
                [call('saved="old"')],
                [call("print('resume',saved,list(_out))"),call("raise RuntimeError('X'*80000+'KNOWN')"),call('import os;os._exit(7)')],
                [call("print('after crash',globals().get('saved'),list(_out))"),call("print('next',list(_out))"),call("print('last',list(_out))")] )):
        extra=[] if i==0 else ['--resume',str(next(sessions.glob('*.jsonl')))]
        code,sec,events=run_print(f'{case}{i}',calls+['ok'],args+extra+['run'])
        print('step',i,'rc',code)
        for m in tool_results(events):
            d=m.get('details') or {}; t=text_of(m);p=t.find('_out[')
            print(' cell',d.get('cell'),d.get('status'),repr(t[:99]),repr(t[p:p+45]) if p>=0 else '')
        print('dill',[(p.name,p.stat().st_size) for p in WORK.rglob('*.dill')])
if case == 'wakebudget':
    one(case,call("import asyncio\nawait asyncio.sleep(1.7)\nprint('A'*150000+'--a')", timeout=1))
if case == 'cleanups':
    one(case,
        call("import asyncio,time\nsentinel='present'\ntry:\n    await asyncio.sleep(30)\nfinally:\n    print('cleanup start')\n    await asyncio.sleep(3.9)\n    print('cleanup done')",timeout=1),
        call("print('after stop',globals().get('sentinel','LOST'))",stop_cell=2),
        call("print('check',globals().get('sentinel','LOST'))"))
if case == 'slowcb':
    # callback in same cell; stopping body should be safe, loop should survive
    one(case,
        call("import asyncio,time\nsentinel=1\ndef slow():\n    print('slow')\n    time.sleep(8)\n    print('unreachable')\nasyncio.get_running_loop().call_soon(slow)\nawait asyncio.sleep(9)",timeout=1),
        call("print('after stop',globals().get('sentinel','LOST'))",stop_cell=2))
if case == 'respawn':
    # a restart in the middle of a batch cannot point into the previous kernel
    one(case,
        call("import asyncio\nawait asyncio.sleep(13)\nprint('AFTER')",timeout=1),
        call("import time\ntry:\n    time.sleep(12)\nexcept KeyboardInterrupt:\n    time.sleep(7)",timeout=1),
        call("print('C'*60000+'THE END')",stop_cell=3))

if case == 'fdwake':
    one(case, call("import os,asyncio\nn=os.write(1,b'RAW_BEFORE\\n')\nawait asyncio.sleep(1.7)\nn=os.write(1,b'RAW_AFTER\\n')\nn=os.write(2,b'RAW_ERR\\n')\nprint('TAGGED')",timeout=1))
if case == 'fdlater':
    source=src.read_text()
    exec(source[source.index('class AcpSession:'):source.index('entered = WORK /')])
    acp=AcpSession(case,[call("import os,asyncio\nawait asyncio.sleep(1.5)\nn=os.write(1,b'RAW_AFTER\\n')\nprint('TAGGED')",timeout=1), 'first','awake',call("print('new cell',_out[2].stdout)"),'second','spare'])
    acp.wait(acp.prompt('go'))
    acp.listen(6)
    t0=len(acp.frames)
    print('pre-2nd',acp.texts())
    acp.wait(acp.prompt('go again'));acp.listen(.5)
    acp.close()
    print('after-2nd',acp.texts())
    for i,(_,f) in enumerate(acp.frames):
        u=(f.get('params') or {}).get('update',{})
        if 'TAGGED' in str(u) or 'RAW_AFTER' in str(u) or 'new cell' in str(u):
            print('before' if i<t0 else 'after',u.get('sessionUpdate'), str(u)[-390:])
if case=='latecancel':
    one(case,
        call("import asyncio,time\ntry:\n    await asyncio.sleep(14)\nfinally:\n    print('A:cleanup start')\n    try:\n        await asyncio.sleep(4.5)\n    except asyncio.CancelledError:\n        print('A:second cancellation')\n        raise\n    print('A:cleanup done')",timeout=1),
        call("await asyncio.sleep(1.8)\ntime.sleep(7)\nprint('B:fine')",timeout=1),
        call("print('C')",stop_cell=2),call("print('D')",stop_cell=3),
        call("await asyncio.sleep(2)\nprint('check',repr(_out[2].stdout))"))
if case=='emptyctx':
    one(case,
        call("import asyncio,time,contextvars\nawait asyncio.sleep(14)",timeout=1),
        call("async def other():\n    time.sleep(2.5)\n    return 'success B'\nawait asyncio.create_task(other(), context=contextvars.Context())",timeout=1),
        call("print('C')",stop_cell=2),
        call("await asyncio.sleep(2)\nprint(_out[3].status, _out[3].result, _out[3].error and _out[3].error[-50:])"))
if case=='acpstream':
    source=src.read_text()
    exec(source[source.index('class AcpSession:'):source.index('entered = WORK /')])
    acp=AcpSession(case,[call("import asyncio\nprint('ORDER_'+'A1')\nawait asyncio.sleep(2.5)\nprint('ORDER_'+'B2')"), 'done'])
    acp.wait(acp.prompt('go'))
    acp.close()
    for t,f in acp.frames:
        u=(f.get('params') or {}).get('update',{})
        if u.get('sessionUpdate') in ('tool_call','tool_call_update') or 'ORDER_A1' in str(u):
            print(t,u.get('sessionUpdate'),u.get('status'),'ORDER_A1' in str(u),'ORDER_B2' in str(u))
if case=='acpcancel':
    source=src.read_text()
    exec(source[source.index('class AcpSession:'):source.index('entered = WORK /')])
    flag=WORK/'entered'
    acp=AcpSession(case,[call('import asyncio\nawait asyncio.sleep(5)\nprint("AAA_DONE")', timeout=1),'first',call(f"from pathlib import Path\nPath({str(flag)!r}).touch()\nawait asyncio.sleep(18)\nprint('BBB_DONE')"),'second','spare'])
    acp.wait(acp.prompt('go')); acp.listen(.5)
    b=acp.prompt('second');acp.listen(20,until=flag.exists)
    acp.send('session/cancel',{'sessionId':acp.session},notify=True)
    print('reply2',acp.wait(b))
    acp.listen(5.5);acp.close()
    print('texts',acp.texts())
    for t,f in acp.frames:
        u=(f.get('params') or {}).get('update',{})
        if 'AAA_DONE' in str(u) or 'BBB_DONE' in str(u):print(t,u.get('sessionUpdate'),str(u)[-210:])

if case in ('packaged','pack-control'):
    one(case,call("print('BUNDLE',type(_out).__name__)"))

if case=='fdcontrol':
    one(case,call("import os,asyncio\nn=os.write(1,b'RAW_BEFORE\\n')\nawait asyncio.sleep(1.7)\nn=os.write(1,b'RAW_AFTER\\n')\nn=os.write(2,b'RAW_ERR\\n')\nprint('TAGGED')",timeout=1),call("await asyncio.sleep(1.2)\nprint('FOREGROUND')"))
if case in ("min", "max", "normal"):
    kw = {"min": {"timeout": 0}, "max": {"timeout": 181}, "normal": {}}[case]
    one(
        case, call("import asyncio\nawait asyncio.sleep(185)", **kw), call("print('finished')", stop_cell=2)
    )
```

```python
# deep.py
import sys, os, json
from pathlib import Path
case = sys.argv[1]
sys.argv[1:] = [str(Path(sys.argv[0]).resolve().parent / case)]
src = Path('scripts/unharnessed-runtime-e2e.py')
__file__ = str(src.resolve())
exec(src.read_text().split('# 1. What each cell')[0])

def rd(r,rid,code):r.send(dict(type='execute',id=rid,code=code))
def cancel(r,rid):r.send(dict(type='interrupt',id=rid))
def view(r,call):
    r.send(dict(type='cells',id=call));print(call,r.until_done(call)[-1])
for typ in ('usercb','gather','native'):
    with scenario(typ) as trace:
        r=Repl(trace)
        try:
            a="import time,asyncio\ndef slow():\n    print('B:begin')\n    time.sleep(4.5)\n    print('B:end')\n"
            a+="await asyncio.gather(asyncio.sleep(9))" if typ=='gather' else "await asyncio.sleep(9)"
            rd(r,'A',a)
            time.sleep(.15)
            b='slow' if typ=='usercb' else 'time.sleep,4.5'
            rd(r,'B',f"asyncio.get_running_loop().call_soon({b})\nawait asyncio.sleep(.2)\nprint('B:fine')")
            time.sleep(.22)
            view(r,'before');cancel(r,'A');time.sleep(3.1);view(r,'after')
            time.sleep(1.5)
            look=r.execute('check',"[(_out[i].status, _out[i].stdout,(_out[i].error or '')[-20:]) for i in [1,2]]")
            print(typ,result(look))
        finally:r.close()
```

```python
# pair.py
import sys, os, json
from pathlib import Path
case = sys.argv[1]
sys.argv[1:] = [str(Path(sys.argv[0]).resolve().parent / case)]
src = Path('scripts/unharnessed-runtime-e2e.py')
__file__ = str(src.resolve())
exec(src.read_text().split('# 1. What each cell')[0])

def rd(r,rid,code):r.send(dict(type='execute',id=rid,code=code))
def cancel(r,rid):r.send(dict(type='interrupt',id=rid))

if case=='prime':
    SRC=OUT.parent/'prime-rt'
print('source',SRC)
for typ in ('child','emptyctx','latecancel','cbnative','tails','locks'):
    with scenario(typ) as trace:
        r=Repl(trace)
        seen=[]
        def finish(*ids):
            end=set(ids)
            while end:
                e=r.read();seen.append(e)
                if e['event']=='done':end.discard(e.get('id'))
        try:
            if typ in ('child','emptyctx'):
                rd(r,'A','import asyncio,time,contextvars\nawait asyncio.sleep(10)');time.sleep(.12)
                extra=',context=contextvars.Context()' if typ=='emptyctx' else ''
                rd(r,'B',"async def other():\n    time.sleep(.8)\n    return 'success B'\nawait asyncio.create_task(other()"+extra+")")
                time.sleep(.25);cancel(r,'A');finish('A','B')
            if typ=='latecancel':
                rd(r,'A',"import asyncio,time\ntry:\n    await asyncio.sleep(8)\nfinally:\n    print('start')\n    try:\n        await asyncio.sleep(.8)\n    except asyncio.CancelledError:\n        print('second cancel')\n        raise\n    print('cleanup done')")
                time.sleep(.12);cancel(r,'A');time.sleep(.12)
                rd(r,'B',"time.sleep(2)");time.sleep(.25);cancel(r,'B');finish('A','B')
            if typ=='cbnative':
                rd(r,'B',"import asyncio,time\nasyncio.get_running_loop().call_soon(time.sleep,6.1)\nawait asyncio.sleep(.05)")
                time.sleep(.2);rd(r,'C',"print('LATE EXECUTED')");finish('B','C')
            if typ=='tails':
                evts=r.execute('A',"'START'+'X'*1140000+'END_PRIMARY'")
                print('repr tail?', 'END_PRIMARY' in json.dumps(evts), evts[-1].keys());continue
            if typ=='locks':
                path=OUT/'sample.txt'
                data=OUT/'payload.dill'
                seen.extend(r.execute('A',f"import threading\nwith open({str(path)!r},'w') as notes: notes.write('intact')\nheld=threading.RLock()\nheld.acquire();held.acquire()\nfree=threading.RLock()"))
                r.send(dict(type='snapshot',id='s',path=str(data),manifest_path=str(OUT/'state.json')));finish('s'); r.close(); r=Repl(trace)
                r.send(dict(type='restore',id='r',path=str(data)));finish('r')
                seen.extend(r.execute('C',"import threading\nacc=[]\ndef run():\n    for key in ['held','free']:\n        obj=globals().get(key)\n        ok=obj is not None and obj.acquire(blocking=False)\n        if ok: obj.release()\n        acc.append((key,ok))\nt=threading.Thread(target=run)\nt.start();t.join()\n(notes.closed,acc)"))
                print('data:',path.read_text(), 'restore:',[e for e in seen if e.get('id')=='r'])
            print(typ,[(e.get('id'),e['event'],e.get('text') or e.get('ename') or e.get('status')) for e in seen if e.get('text')!='\n'])
        finally:r.close()
```

</details>
