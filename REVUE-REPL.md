# Revue du REPL après R1–R8 — 20 décembre 2026

**Ne pas livrer en l’état.** Les correctifs d’Opus résolvent les scénarios du [contre-audit](CONTRE-AUDIT-REPL.md), mais pas toutes les variantes. Deux risques prioritaires : `stop_cell` peut encore supprimer le noyau d’une cellule coopérative, et `session/cancel` peut être suivi d’un nouvel appel Python sans nouveau prompt. L’archive produite avec l’index actuel reste inutilisable pour le REPL.

Revue du **disque**, fichiers non suivis inclus, sur `vscode`, HEAD `468387e37c33dcb8b5ddddc6a5ed9479f7d25f54`. Binaire debug reconstruit hors ligne, macOS arm64, vrai CLI/ACP, fournisseur simulé, vrais noyaux ; également protocole Python direct (3.13.9). **129/129** contrôles existants repassés : `cells` 48, `wakes` 14, `kernel-restore` 15, `runtime` 52. La dernière suite pilote le runtime directement. Les reproductions ci-dessous s’ajoutent à ces contrôles ; elles ne sont pas incluses dans ce total. Pas de modification du code, des tests ou de l’index. Pas de VSIX, de Linux, de Windows ni de vérification visuelle du panneau.

## État par rapport à la demande

| Point | Verdict sur la version relue |
|---|---|
| R1 / R4 — ciblage et retrait | Les tests à un niveau, les callbacks ordinaires, `gather` et la livraison unique passent. **Encore destructeur** avec un descendant ou un nettoyage tardif (V1, V3). |
| R2 — distribution | **Bloqué à l’intégration**, pas une absence de code dans le checkout (V4). |
| R3 — numérotation | Validé sur les cas essayés. Outre le crash de la suite, reprise avec snapshot absent et `kernel-cells.json` supprimé, puis corrompu : après 2, 3 et 4, résultats 6 et 7, le bootstrap prend 5. |
| R5 — annulation ACP | Une cellule encore active est arrêtée silencieusement. **Une fin déjà en attente peut relancer l’agent** (V2). |
| R6 — E/S brutes | Pas de perte retrouvée. Avant/après détachement et avec une autre cellule attachée : octets présents une seule fois, marqués non attribués. |
| R7 — journal | Chaîne sous le plafond et perte partielle nominale validées. **Des pointeurs impossibles subsistent** (V7) ; double formatage (V8). |
| R8 — admission | `call_soon(time.sleep, …)` corrigé. **Un sélecteur utilisateur contourne encore la garde** (V6). |
| Autres écarts | Budgets avec note et enveloppe, `pythonCellTimeoutMs` dont 0, streaming ACP, steering, images et restauration : contrôles au vert. Le détecteur de polling peut couper une réponse utile (V5). Le contrat local de `await bash()` n’est pas remis en cause. |

## V1 · P0 · Interrompre A touche B et peut détruire le noyau (R1/R4)

**`nested`** : A dort. B fait `await asyncio.create_task(parent(), context=contextvars.Context())` ; `parent()` fait `await asyncio.create_task(leaf())`, qui bloque 2,7 s. `stop_cell=2` produit `KeyboardInterrupt` dans **A et B**. Aucun objet attendu en commun. Témoins : sans contexte explicite, ou avec une seule génération dans le contexte vide, B réussit. La même erreur apparaît avec le contexte copié de A.

**`foreignrestart`** : même arbre, avec `context=ac` (`ac` copié dans A), et un `finally` bloquant dans la feuille de B. `Cell 2 ignored its interrupt`, `kernelRestarted=true`, `after stop LOST`, B en `KernelShutdown`. En protocole direct (`foreignpin`), les deux sondes après ~3 s disent à la fois `loop={id: A, confirmed: true}` **et** `cancel_pending=[A]`, `seen=0`, alors que la feuille de B tient la boucle. Sans retrait, A finit en `KeyboardInterrupt`. Témoin avec le contexte normal : `loop.id=B`, B réussit.

- [repl.py:617–623](unharnessed-runtime/src/rlm/repl.py#L617) mémorise le créateur du premier enfant mais ne consulte pas le propriétaire de la tâche parente pour ses descendants. La feuille hérite d’une valeur vide ou de A. [Le handler](unharnessed-runtime/src/rlm/repl.py#L904) l’interrompt comme orpheline ou comme tâche de A. Les écritures ont une divergence voisine : avec le contexte copié de A, `print` dans B a modifié `_out[2].stdout` et laissé `_out[3].stdout` vide (`outctx`, [ligne 805](unharnessed-runtime/src/rlm/repl.py#L805)).
- [manager/mod.rs:824–841](crates/uh-core/src/kernel/manager/mod.rs#L824) calcule `delivered`, puis retire sur `holder == request_id && !progressed` **avant** de tenir compte du cancel en attente. L’absence de `cancel_pending` n’est pas non plus un accusé de réception positif.

**Attendu** : propager transitivement le propriétaire de la tâche créatrice, indépendamment du contexte utilisateur. Ne pas traiter une attribution contradictoire comme preuve de refus. Tester séparément la cible vraiment réfractaire et l’enfant d’un tiers. Ne pas modifier la sémantique normale de deux tâches qui attendent volontairement la même `Task`.

## V2 · P0 · Un nouvel appel Python après la confirmation d’annulation (R5)

**`cancelfile`** : A se détache après 1 s, tour 1 terminé. Pendant l’appel B du tour 2, A **a déjà fini** et attend d’être livrée. Annulation de B. Trace ACP : réponse `stopReason=cancelled` à 6,25 s, nouvel outil à 6,29 s, `NOW_NEXT` terminé à 6,51 s. Avant toute nouvelle saisie, le fichier témoin `unexpected` existe et le client a reçu `third`. Le JSONL du même scénario (`acpdoneabort`) place `background_cell_completion` de A entre le résultat annulé et la nouvelle action. Témoins `acpslowabort` / `acpfastabort` : si A tourne encore à l’annulation, c’est bien la prochaine demande explicite qui récupère son rapport.

[Le provisioner](crates/uh-core/src/kernel/provisioner.rs#L427) ne marque silencieux que les identifiants encore actifs. Une fin peut déjà être dans `background_cells`, voire [remise dans la file de réveils ACP](crates/uh-daemon/src/acp/mod.rs#L328). [La clôture du tour](crates/uh-daemon/src/acp/prompt.rs#L973) efface l’annulation puis relance les réveils. **Attendu** : empêcher l’admission des réveils de cellules antérieurs au cancel, y compris ceux déjà extraits ou remis en file. Conserver ces résultats pour le prochain `ipython` explicite, sans vider les réveils d’autres origines.

## V3 · P1 · La grâce est décomptée avant que la cible puisse réagir (R1)

- **`lateclean`** : B bloque 3,75 s ; l’arrêt de A est demandé environ 1 s après le début de B. A entre ensuite dans `finally: time.sleep(1.3)`. Environ **0,5 s de nettoyage effectif** avant redémarrage : `cleanup start`, `after stop LOST`, pas de `cleanup done`. En protocole direct (`syncpin`), laisser finir donne B `ok`, A `cleanup done` puis `KeyboardInterrupt`. Autre témoin : `await asyncio.sleep(1.3)` passe. Même sans ce décalage, un nettoyage synchrone de 4,6 s est coupé à ~3,25 s (`syncfinalpeer`), contrairement à son équivalent asynchrone.
- **`lateasync`** : A attend ; B bloque 8,7 s. Première tentative : `Blocked`. B finit et A entre dans un nettoyage **asynchrone de 5,3 s**. Deuxième `stop_cell=2` : `still running 10 s later`, noyau détruit après seulement ~2,3 s de nettoyage. Sans deuxième demande, `cleanup done`, état conservé (`asyncwait`).

[Le premier envoi](crates/uh-core/src/kernel/manager/mod.rs#L740) sert de point de départ [aux deux délais](crates/uh-core/src/kernel/manager/mod.rs#L769), même après `Blocked`. Deux observations espacées de 250 ms suffisent à déclarer la cible réfractaire, sans établir depuis quand elle bloque. **Attendu** : séparer envoi, livraison effective et durée du blocage imputable à la cible. Accorder la grâce annoncée à partir de la livraison, sans renvoyer le signal ; si une limite synchrone différente est voulue, la documenter. Une nouvelle demande ne doit pas faire payer à A le délai passé derrière B.

## V4 · Bloquant pour le paquet actuel · Le runtime de l’archive ne démarre pas (R2)

Rejoué avec le binaire reconstruit : [CLI](scripts/unharnessed-package.sh#L80) et [VSIX](vscode/scripts/package.mjs#L61) énumèrent les entrées de Git. [L’import](unharnessed-runtime/src/rlm/repl.py#L40) dépend de `outputs.py`, toujours absent de `git ls-files`. Dans l’archive CLI extraite : `ModuleNotFoundError: No module named 'rlm.outputs'`, **malgré un exit 0**. Ajout du seul `outputs.py` dans **la copie extraite**, avec un nouveau HOME : `BUNDLE OutputLog`. C’est un problème de composition du paquet actuel, pas un échec attendu une fois les fichiers inclus. Le VSIX partage le risque par lecture, il n’a pas été exécuté.

À inclure lors de l’intégration, sans mélanger les autres modifications locales : `unharnessed-runtime/src/rlm/outputs.py`, `crates/uh-core/src/kernel/cell_wake.rs`, `crates/uh-core/src/tools/{ipython_view,busy_wait}.rs`, `scripts/unharnessed-{cells,runtime}-e2e.py`. Vérifier une vraie cellule dans le paquet, pas seulement le code de sortie de l’agent.

## V5 · P1 · Le détecteur de polling peut couper la réponse définitive

**`spinlast`** : une cellule dort 2,2 s (`timeout=1`). Cinq `print('idle-a')`, puis `await asyncio.sleep(2)`. Le **même résultat** contient `EXPECTED FINISH` et `your turn ends here`. Pas de réponse `FINAL ANSWER`, pas de réveil : la seule fin vient d’être consommée. Avec une sixième vérification courte (`spinnormal`), la fin arrive après le tour et produit bien `FINAL ANSWER`. Sur le binaire d’avant R1–R8, `spinlast` rend aussi `FINAL ANSWER`.

[Le détecteur](crates/uh-core/src/tools/ipython.rs#L1069) tient compte [des fins encore dues](crates/uh-core/src/kernel/provisioner.rs#L445). Juste après, [l’outil les prend](crates/uh-core/src/tools/ipython.rs#L1079) mais [conserve `terminate`](crates/uh-core/src/tools/ipython.rs#L1191). Le tour finit avant que le modèle lise le rapport. **Attendu** : si l’appel apporte une nouvelle fin utile, en laisser faire l’analyse au modèle, réinitialiser la série ; ne pas doubler le réveil.

**`pandas`** : sans aucun travail de fond, `tables[0].tail(3)` à `tables[7].tail(3)` sur huit vrais DataFrames distincts. Avertissement à la 5e lecture, arrêt à la 7e. La 8e lecture et la réponse sont perdues. [La normalisation](crates/uh-core/src/tools/busy_wait.rs#L169) efface l’index, [`.tail(`](crates/uh-core/src/tools/busy_wait.rs#L315) suffit pour une sonde, [la règle de répétition](crates/uh-core/src/tools/busy_wait.rs#L98) marche même sans travail en cours. Cette dernière propriété est volontaire pour une **commande réellement identique**, pas pour des inspections distinctes. Témoin : même reproduction avec une classe Python simple (`df`), les huit passent sur l’ancien binaire. Distinguer une sonde de handle d’une lecture de données, et les répétitions exactes des appels à des objets différents.

## V6 · P1 · Un callback utilisateur peut encore passer pour la boucle libre (R8)

**`cbselector`** : `s = selectors.DefaultSelector(); loop.call_soon(s.select, 8)`, puis un `await` dans B, `timeout=1`. La cellule suivante (`timeout=6`) est annoncée non démarrée puis s’exécute après 7 s : `LATE EXECUTED`, `check True`. Pas de refus à 5 s. Témoin `cbselectcontrol` avec `time.sleep` : `KernelBusy`, `check False`. Sur le protocole direct (`selectorpin`), trois sondes jusqu’à 5,6 s d’attente : `waiting=['C']`, `loop=null`, `seen=0`, puis C passe en `ok`.

[Le test du sélecteur](unharnessed-runtime/src/rlm/repl.py#L359) cherche `_run_once` **n’importe où** dans la pile, même au-dessus de `Handle._run`. [La détection](unharnessed-runtime/src/rlm/repl.py#L420) renvoie alors `None` avant d’inspecter le callback, et [la garde](unharnessed-runtime/src/rlm/repl.py#L521) réinitialise son chrono. Vérifier le véritable appel par la boucle (ou son sélecteur propre), sans masquer un callback déjà en cours. Il s’agit d’un refus **absent**, pas d’une exécution après un refus explicite.

## V7 · P1 · Trois promesses de lecture que `_out` ne peut pas tenir (R7)

| Cas | Observation sur le binaire | Cause et correction attendue |
|---|---|---|
| `evictbefore` | 31 Mi caractères déjà retenus par quatre cellules actives. A finit avec un `repr` de 1,4 M. **Avant même de livrer son rapport**, `_out.get(2) is not None` est `False`, mais le modèle lit `1,390,102 characters omitted; read them from _out[2].result`. Contrôle à 840 000 : A existe. | [outputs.py:217–226](unharnessed-runtime/src/rlm/outputs.py#L217) bascule A en cellule terminée ; [l’éviction](unharnessed-runtime/src/rlm/outputs.py#L246) peut donc la choisir. `finish` renvoie les pertes calculées **avant** l’éviction. Recontrôler l’appartenance après `_evict()` avant de publier `done`. |
| `restartptr` | La cible imprime 65 000 caractères après SIGINT, résiste, noyau redémarré. Le nouvel appel voit `[3, 4]` mais le rapport dit `35,431 characters omitted; read them from _out[2].stdout`. Lecture suivante : `None`. | [Le retrait forcé](crates/uh-core/src/kernel/manager/mod.rs#L939) n’a pas de `done.unrecorded` ; [le défaut est `false`](crates/uh-core/src/kernel/manager/execution.rs#L247), y compris [pour un tiers arrêté](crates/uh-core/src/kernel/manager/requests.rs#L859). Invalider les références aux résultats de l’ancien noyau, y compris les rapports en attente, sans supprimer les extraits récupérés. |
| `errorloss` | Cause de 5 M de caractères suivie d’une petite exception. Le texte final ne fait que 355 caractères et annonce `read the whole traceback from _out[4].error` ; `_out[4].dropped == {'error': 806071}`. Aucun avertissement de cette perte dans la réponse. | [Le préfixe](unharnessed-runtime/src/rlm/repl.py#L1063) est écrit avant de connaître les pertes. Faire dépendre la promesse du journal réellement disponible. Le petit message final ne déclenche pas de second marqueur Rust. |

## V8 · P2 · L’exception est encore formatée deux fois

**`errorfmt`** : `__str__` compte ses appels. Sur une seule exception utilisateur : `[1, 2, 3, 4]`, trace `formatted 3` ; binaire précédent : `[1, 2]`. [La garde](unharnessed-runtime/src/rlm/repl.py#L1151) fabrique déjà l’événement ; [le gestionnaire](unharnessed-runtime/src/rlm/repl.py#L1218) le remplace par un second, chacun appelant le formateur de trace et `str(exc)`. Coût doublé et effets de bord possibles dans le code utilisateur. Faire circuler une seule représentation de l’échec puis en dériver le journal et l’événement plafonné, en gardant le cas spécifique de `CancelledError`.

## Rejeu et preuves

- Binaire relu : `35595580f18ba2019f174ca5c446370b96dd77870f03fc19335b294c7997f04b` (SHA-256). Les résultats de référence « avant » viennent du binaire `unharnessed-before` et du `pkg_before` conservés avant les corrections du contre-audit, **pas** de HEAD seul.
- Dossier local : `/var/folders/j8/r3xg71dn0v3ch77_ptxd76r40000gn/T/repl-review3-q4qk5wp8/`. `suites.sh` et les quatre `.log` ; `archive.sh`, `archive.log` et `pack/` ; `protocol/` pour les échanges directs. `first/`, `more/`, `timing/`, `delivery/`, `bounds/`, `memory/`, `confirm/`, `baseline/` pour les sondes et témoins (`.out` : commande et sortie complète). `review.py` et `replay{0,1,2}.{sh,log}` : deuxième passage du pilote ci-dessous, chaque log indique son propre répertoire de traces. Ne pas réutiliser un HOME ou une ancienne session pour les rejouer.
- Le pilote imprime les résultats, **pas** un verdict automatique : comparer aux observations ci-dessus. Il réutilise les helpers E2E existants, sans les modifier. Sans arguments, il lance les douze cas. Sélection possible : `nested foreignrestart lateclean lateasync cancelfile spinlast pandas cbselector evictbefore restartptr errorloss errorfmt`.

Depuis la racine du dépôt :

```sh
cargo build --offline --locked -p uh-cli --bin unharnessed
D=$(mktemp -d)
export UNHARNESSED_BIN="$PWD/target/debug/unharnessed"
unset UNHARNESSED_PACKAGE_DIR UNHARNESSED_KERNEL_PYTHON
sed -n '/^```python$/,/^```$/p' REVUE-REPL.md | sed '1d;$d' > "$D/review.py"
python3 -u "$D/review.py" foreignrestart cancelfile spinlast
# Suites inchangées
python3 scripts/unharnessed-cells-e2e.py "$D/cells"
python3 scripts/unharnessed-wakes-e2e.py "$D/wakes"
python3 scripts/unharnessed-kernel-restore-e2e.py "$D/restore"
UNHARNESSED_KERNEL_PYTHON="$PWD/unharnessed-runtime/.venv/bin/python" python3 scripts/unharnessed-runtime-e2e.py "$D/runtime"
```

<details>
<summary>Pilote autonome des douze reproductions CLI/ACP</summary>

```python
import json, re, sys, tempfile
from pathlib import Path

wanted = set(sys.argv[1:])
src = Path('scripts/unharnessed-cells-e2e.py').resolve()
__file__ = str(src)
source = src.read_text()
sys.argv[1:] = [tempfile.mkdtemp(prefix='repl-review-run-')]
exec(source[:source.index('# 1. A long output')])
exec(source[source.index('class AcpSession:'):source.index('entered = WORK /')])
print('Traces:', OUT, 'binaire:', BIN, flush=True)


def run(case, *responses):
    if wanted and case not in wanted:
        return
    print('===', case, flush=True)
    if case == 'cancelfile':
        acp = AcpSession(case, list(responses))
        try:
            acp.wait(acp.prompt('1'))
            turn = acp.prompt('2')
            acp.listen(20, until=(WORK / 'entered').exists)
            assert (WORK / 'entered').exists()
            acp.listen(2)
            acp.send('session/cancel', {'sessionId': acp.session}, notify=True)
            print(acp.wait(turn))
            acp.listen(2.5)
            print('avant toute relance:', acp.texts(), 'fichier:', (WORK / 'unexpected').exists())
        finally:
            acp.close()
        return
    rc, sec, events = run_print(case, list(responses), ARGS + ['run'])
    print('exit', rc, 'time', round(sec, 2))
    for m in messages(events):
        text = text_of(m)
        if m.get('role') == 'assistant' and not text:
            continue
        d = m.get('details') or {}
        print(m.get('customType') or m.get('role'), d.get('cell'),
              'restart' if d.get('kernelRestarted') else '',
              repr(text if len(text) < 1200 else text[:205] + ' ... ' + text[-128:]))
        if len(text) >= 1200:
            print(re.findall(r'\[\.{3}[^\n]{0,230}\.{3}\]|E_DONE[^\n]+', text)[:6])


run('nested',
    call("import asyncio,time,contextvars\nsentinel=1\nac=contextvars.copy_context()\nawait asyncio.sleep(10)", timeout=1),
    call("async def leaf():\n    time.sleep(2.7)\n    return 'success B'\nasync def parent():\n    return await asyncio.create_task(leaf())\nawait asyncio.create_task(parent(),context=contextvars.Context())", timeout=1),
    call("print('C',globals().get('sentinel','LOST'))", stop_cell=2),
    call("print('check', _out[3].status, _out[3].result, _out[3].error and _out[3].error[-110:])"),
    'done',
    *(["awake"] * 6),
)

run('foreignrestart',
    call("import asyncio,time,contextvars\nsentinel=1\nac=contextvars.copy_context()\nawait asyncio.sleep(18)", timeout=1),
    call("async def leaf():\n    try:\n        time.sleep(6.5)\n    finally:\n        time.sleep(4.5)\n    return 'success B'\nasync def parent():\n    return await asyncio.create_task(leaf())\nawait asyncio.create_task(parent(),context=ac)", timeout=1),
    call("print('after stop',globals().get('sentinel','LOST'))", stop_cell=2),
    call("print('check',globals().get('sentinel','LOST'))"),
    'done',
    *(["awake"] * 6),
)

run('lateclean',
    call("import asyncio,time\nsentinel='present'\ntry:\n    await asyncio.sleep(20)\nfinally:\n    print('cleanup start',time.monotonic()-t0)\n    time.sleep(1.3)\n    print('cleanup done')", timeout=1),
    call("t0=time.monotonic()\ntime.sleep(3.75)\nprint('B:fine',time.monotonic()-t0)", timeout=1),
    call("print('after stop',globals().get('sentinel','LOST'))", stop_cell=2),
    call("print('check',globals().get('sentinel','LOST'))"),
    'done',
    *(["awake"] * 6),
)

run('lateasync',
    call("import asyncio,time\nsentinel='present'\ntry:\n    await asyncio.sleep(25)\nfinally:\n    print('cleanup start',time.monotonic()-t0)\n    await asyncio.sleep(5.3)\n    print('cleanup done')", timeout=1),
    call("t0=time.monotonic()\ntime.sleep(8.7)\nprint('B:fine',time.monotonic()-t0)", timeout=1),
    call("print('first stop')", stop_cell=2),
    call("print('retry soon')", timeout=9),
    call("print('after stop',globals().get('sentinel','LOST'))", stop_cell=2),
    call("print('check',globals().get('sentinel','LOST'))"),
    'done',
    *(["awake"] * 6),
)

run('cancelfile',
    call("import asyncio\ntry:\n    await asyncio.sleep(2)\n    print('AA'+'A_DONE')\nfinally:\n    await asyncio.sleep(0)\n    print('AA'+'A_FINALLY')", timeout=1),
    'first',
    call(f"from pathlib import Path\nPath({str(WORK / 'entered')!r}).touch()\ntry:\n    await asyncio.sleep(18)\nfinally:\n    await asyncio.sleep(0.85)\n    print('BB'+'B_FINALLY')"),
    call(f"from pathlib import Path\nPath({str(WORK / 'unexpected')!r}).touch()\nprint('NO'+'W_NEXT')"),
    'third',
    'spare',
    'spare',
)

run('spinlast',
    call("import asyncio,time\nawait asyncio.sleep(2.2)\nprint('EXPECTED FINISH')", timeout=1),
    call("print('idle-a')"),
    call("print('idle-a')"),
    call("print('idle-a')"),
    call("print('idle-a')"),
    call("print('idle-a')"),
    call("await asyncio.sleep(2)"),
    'FINAL ANSWER',
    'SPARE',
)

run('pandas',
    call("import pandas as pd\ntables=[pd.DataFrame({\"n\":[n*100+i for i in range(8)]}) for n in range(8)]"),
    call("tables[0].tail(3)"),
    call("tables[1].tail(3)"),
    call("tables[2].tail(3)"),
    call("tables[3].tail(3)"),
    call("tables[4].tail(3)"),
    call("tables[5].tail(3)"),
    call("tables[6].tail(3)"),
    call("tables[7].tail(3)"),
    'FINAL ANSWER',
    'SPARE',
)

run('cbselector',
    call("import asyncio,time,selectors\ns=selectors.DefaultSelector()\nasyncio.get_running_loop().call_soon(s.select,8)\nawait asyncio.sleep(0.2)\nprint('B:fine')", timeout=1),
    call("late=True\nprint('LATE EXECUTED')", timeout=6),
    call("print('check',globals().get('late',False))"),
    'done',
    *(["awake"] * 6),
)

run('evictbefore',
    call("import asyncio,sys\ngate=asyncio.Event()\ngate2=asyncio.Event()\nawait gate.wait()\n'Q'*1400000+'END_RESULT'", timeout=1),
    call("n=sys.stdout.write('x'*(4*1024**2))\nn=sys.stderr.write('y'*(4*1024**2))\nawait gate2.wait()", timeout=1),
    call("n=sys.stdout.write('x'*(4*1024**2))\nn=sys.stderr.write('y'*(4*1024**2))\nawait gate2.wait()", timeout=1),
    call("n=sys.stdout.write('x'*(4*1024**2))\nn=sys.stderr.write('y'*(4*1024**2))\nawait gate2.wait()", timeout=1),
    call("n=sys.stdout.write('a'*(4*1024**2))\nn=sys.stderr.write('b'*(3*1024**2))\ngate.set()\nawait asyncio.sleep(.2)\nprint('E_DONE before any writes', _out.get(2) is not None, list(_out))"),
    call("print('look up A',list(_out), _out.get(2))\ngate2.set()"),
    'done',
    *(["awake"] * 6),
)

run('restartptr',
    call("import time,os\ntry:\n    time.sleep(12)\nexcept KeyboardInterrupt:\n    print('this will not be available'+'t'*65000+'END_BEFORE_RESTART')\n    time.sleep(7)", timeout=1),
    call("print('after stop',list(_out))", stop_cell=2),
    call("print(_out.get(2))"),
    'done',
    *(["awake"] * 6),
)

run('errorloss',
    call("raise ValueError('START_'+'E'*5000000+'_END')"),
    call("print(len(_out[-1].error),_out[-1].dropped,_out[-1].error[-40:])"),
    call("try:\n    raise ValueError('CAUSE'+'z'*5000000+'ENDCAUSE')\nexcept Exception as exc:\n    raise RuntimeError('FINAL MESSAGE') from exc"),
    call("print(len(_out[-1].error),_out[-1].dropped,_out[-1].error[-45:])"),
    'done',
    *(["awake"] * 6),
)

run('errorfmt',
    call("counts=[]\nclass Oops(Exception):\n    def __str__(self):\n        counts.append(len(counts)+1)\n        return f'formatted {len(counts)}'\nraise Oops()"),
    call("print('str() calls',counts,'_out',_out[-1].error[-50:])"),
    'done',
    *(["awake"] * 6),
)
```

</details>
