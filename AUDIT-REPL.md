# Audit du cœur du REPL — Unharnessed face à Prime Agent

**18 décembre 2026 · branche `vscode` · audit du travail non committé, pas de HEAD seul.**

**Verdict : ne pas valider le portage en l’état.** Les huit lignes de la capture ont une implémentation ou un acquis local. Le défaut le plus grave est reproductible : demander l’arrêt d’une cellule parfaitement coopérative peut tuer une autre cellule, voire **redémarrer tout le kernel et perdre les variables**. Autres écarts importants : travail annoncé « en cours » sans identifiant alors qu’il n’a pas démarré, résultats riches perdus et budget de contexte multiplié par le nombre de fins de cellules. Il faut corriger ces chemins, pas remplacer le runtime.

Ce fichier est la passation au prochain agent. Il contient les observations, les chemins de code, les scénarios, les critères d’acceptation et [un pilote rejouable](#pilote). **Aucun correctif de production dans cet audit.**

## 1. Les huit lignes de la capture

La colonne « Nous » de l’image décrit le point de départ. Le tableau ci-dessous décrit **le disque après le portage**. « Validé » ne signifie pas que toutes les combinaisons de plateformes ou de bibliothèques ont été testées.

| # | Fonction de l’image | Verdict sur l’arbre actuel | Preuve et limite |
|---|---|---|---|
| 1 | Exécution de cellules concurrentes | **Oui, coopérative**, admission incomplète | Une cellule en `await` et une nouvelle cellule avancent dans le même `__main__`. Deux cellules détachées coopératives restent indépendantes dans `target-ok`. Avec un blocage synchrone, voir A1–A3. Ce n’est ni du parallélisme CPU ni deux appels de premier plan. |
| 2 | Passage automatique en arrière-plan | **Oui sur délai, partiel pour la parité Prime** | Sortie partielle, poursuite et retour par outil ou réveil CLI/ACP fonctionnent pour du texte. Le steering existe localement mais n’abrège pas l’attente (A4). Voir aussi B1, B2, B3. |
| 3 | `timeout` par cellule, 1 à 180 s | **Validé sur le vrai outil** | `timeout=0` ramené à 1 s, absence → 60 s, `181` → 180 s. C’est le temps d’attente, pas une limite de vie. Le schéma peut mieux l’expliquer (A5). |
| 4 | Arrêt d’une cellule précise avec `stop_cell` | **Partiel, bloquant** | OK pour la cible seule et pour deux `await`. Échec d’isolation avec un tiers synchrone ou sa sous-tâche (A1, A2) ; pas toujours de numéro utilisable (A3). |
| 5 | Protection du protocole contre les interruptions | **Trames renforcées, journal incohérent dans un cas** | SIGINT masqué, masque hérité retiré, stratégie de repli simulée : trames JSON intactes et cellule suivante fonctionnelle. Cela ne garantit ni le bon ciblage ni la présence dans `_out` des caractères déjà envoyés (A2, C2). |
| 6 | Début et fin des longues sorties | **Oui pour les flux Python attribués, pas de bout en bout** | Les 200 000 caractères de contrôle fonctionnent. Perte de la fin des très grands `repr`/erreurs et du flux brut ; marqueur parfois impossible à honorer ; 90 296 caractères reçus en une seule réponse (B1, C1–C3). |
| 7 | Restauration sans réouverture destructive des fichiers | **Validé pour les cas dill testés** | `w`, `w+`, `x`, chemin supprimé, fichier imbriqué, fd brut refusé individuellement, deux reprises. Garder la protection ; limites D1–D3. |
| 8 | Restauration correcte des `RLock` | **Acquis local conservé** | Verrou détenu deux fois lors du premier snapshot, libre à la reprise, acquisition non bloquante par un **autre thread**, y compris dans une collection et sur une deuxième reprise. Ne pas revenir au comportement de Prime sur ce point. |

### Référentiel et méthode

- Unharnessed : `468387e37c33dcb8b5ddddc6a5ed9479f7d25f54` **+ arbre de travail**. `git diff` seul oublie notamment `crates/uh-core/src/tools/ipython_view.rs`, `unharnessed-runtime/src/rlm/outputs.py`, `scripts/unharnessed-cells-e2e.py` et `scripts/unharnessed-runtime-e2e.py`, tous non suivis au moment du contrôle. Les inclure au moment d’intégrer. Ne pas embarquer par inadvertance les changements utilisateur `CLAUDE.md` → `AGENTS.md`, `crates/uh-ai/src/models_generated.rs`, `scripts/unharnessed-antigravity-e2e.py`.
- Prime : [révision `e529ddb71d48505a391db900e0b2f7cedc4ed30a`](https://github.com/PrimeIntellect-ai/prime-agent/tree/e529ddb71d48505a391db900e0b2f7cedc4ed30a), sources de la comparaison initiale relues, **pas** une nouvelle promesse sur `main` ni une nouvelle exécution complète de Prime. Les différences avec Prime et les défauts de contrat local sont deux sujets distincts : certains défauts peuvent exister des deux côtés.
- macOS arm64, `cargo build --offline --locked -p uh-cli --bin unharnessed`, debug, vrai `target/debug/unharnessed`, faux fournisseur de réponses déterministes et kernel réel. Python du kernel CLI observé : 3.11.14 ; runtime direct : 3.13.9 ; dill 0.4.1. Contrôle du contenu installé de `repl.py`, `bash.py`, `outputs.py` contre les sources. Pas de test sur Windows natif ou Linux, pas d’inférence facturée. Je mesure le contenu des `message_end` et les trames ACP, pas le fichier de log brut ni les tokens réellement facturés par un fournisseur.
- Chemins abrégés : `R/` = `unharnessed-runtime/src/rlm/` ; `K/` = `crates/uh-core/src/kernel/` ; `M/` = `K/manager/` ; `T/` = `crates/uh-core/src/tools/` ; `S/` = `crates/uh-core/src/session_engine/` ; `ACP/` = `crates/uh-daemon/src/acp/`. Lignes valables avant correction ; chercher le symbole si elles bougent.
- **P0** : perte d’état ou arrêt de travail non ciblé. **P1** : contrat observable non tenu. **P2** : durcissement, compatibilité ou fonctionnalité supplémentaire. Les cas « lecture » sont indiqués séparément des reproductions. Hors périmètre : sub-agents, factory, garde-fichiers, shells persistants, `host_request_sync`, refonte générale de l’interface et du prompt.

## 2. A — Exécution, interruption et identifiants

### A1 · P0 · `stop_cell` détruit le kernel si une autre cellule tient la boucle — reproduit `target`

Séquence du **vrai binaire**, trois appels `ipython` consécutifs (cellule 1 = bootstrap dans ce montage) :

```python
# A, timeout=1 → cellule 2
import asyncio, time
x = 42
await asyncio.sleep(15)

# B, timeout=1 → cellule 3
print('B')
time.sleep(8)
print('B-finished')

# C, stop_cell=2
print('is x here', 'x' in globals())
```

Sortie observée, extraits de **la réponse C** :

```text
Cell 2 ignored its interrupt, so the kernel was restarted: variables not saved in its last snapshot are lost.
is x here False
[Cell 2 ended with an error in the background after 5.0 s]
KernelRestarted: The cell ignored its interrupt, so the kernel was restarted; ...
[Cell 3 ended with an error in the background after 4.0 s]
B
KernelShutdown: Kernel has been shut down
```

A n’intercepte même pas l’annulation. C’est B qui occupe l’unique thread. `R/repl.py:542–579` demande `task.cancel()` à A sans injecter de `KeyboardInterrupt` dans la tâche racine de B, ce qui est souhaitable. Mais A ne peut pas traiter l’annulation avant que B rende la main. `M/mod.rs:776–819` assimile l’absence de `done` en 3 s à un refus de la cible. `retire_for_ignored_interrupt` (`:603–623`) passe en `Shutdown` ; `M/teardown.rs:148–193` rejette tout le monde et tue le processus.

**Deuxième défaut confirmé sur la même trace** : C répond `status: ok, kernelRestarted: false` dans `details` alors que son texte annonce le redémarrage. `T/ipython.rs:736–789` ajoute une note textuelle après `execute_ipython_call` ; `:674–681` ne connaît que le booléen du parcours UI précédent. À l’inverse, la branche du timer de `M/mod.rs:814–816` peut annoncer une retraite alors que le helper vient de faire un retour anticipé. Cette dernière course est une lecture, pas une reproduction.

**Correction attendue** : faire remonter l’identité du détenteur réel de la boucle et l’état de traitement de l’interruption. Distinguer « annulation demandée, en attente d’un tiers », « exécutée », « terminée avant l’arrêt » et « cible qui continue après livraison ». Si le tiers bloque, retourner un état borné et exploitable, ne pas lancer C comme si A était arrêtée et ne pas tuer B. Conserver une escalade bornée pour le vrai récalcitrant. Arbitrer atomiquement `done` contre retraite ; propager le résultat effectif jusque dans `details`. Ne pas simplement augmenter les 3 secondes. Éviter de traiter une annulation de tour comme un motif de retraite globale sans réexaminer la même condition (`M/requests.rs:388–430`).

**Acceptation** : `target` conserve `x`, B finit normalement, A s’arrête dès que possible, aucune relance silencieuse de C. `target-ok` et l’actuel `stop_ignored` restent verts. En cas de redémarrage réel, texte, motif, indicateur structuré et informations d’état perdu concordent.

### A2 · P0 · SIGINT peut aussi interrompre une sous-tâche d’une autre cellule — reproduit `child` et `child-cli`

Variante de A1 : B fait `await asyncio.create_task(child())`, où `child` écrit `start`, appelle `time.sleep(2.5)` puis renvoie une valeur. Au signal `interrupt` ciblant **A seulement** :

```text
A error KeyboardInterrupt ; A done error 1
B error KeyboardInterrupt ; B done error 2
lecture suivante : ('error', 'error')
```

Sur le binaire, `stop_cell=2` produit `Stopped cell 2.` puis `after A error` ; l’erreur de la cellule 3 est dans `child`, et la lecture suivante de son statut et du résultat donne `error None`. Ce cas ne dépend pas de la grâce de 3 s. Contrôle positif `target-ok` : arrêter 3 quand 2 et 3 sont toutes deux en `await asyncio.sleep(...)` laisse 2 finir avec `A-ok`, statuts `ok error`.

**Cause** : `R/repl.py:567–577` exempte les wrappers `_cell_tasks` et les tâches racines de `_running_cells`, pas les `Task` enfants d’une autre cellule. Le handler lève donc `KeyboardInterrupt` dans l’enfant de B ; B attend cet enfant. `R/repl.md:138–141,162–170` promet un ciblage qui ne tient pas dans cette topologie. La branche est aussi présente chez Prime (`repl.py:602–619`) : ne pas la recopier sans contrôle.

**Correction attendue** : vérifier l’identité d’exécution héritée par contexte, y compris dans les tâches filles et callbacks, et ne jamais injecter une exception synchrone dans le contexte d’une autre cellule vivante. Garder le déblocage pour un enfant de la cible. Prévoir le cas sans propriétaire certain et l’articuler avec A1. Ne pas prendre un verrou potentiellement déjà détenu sur le thread principal dans le handler.

**Acceptation** : l’enfant de B finit, B renvoie la valeur prévue et ne porte aucune erreur ; une seule paire `error/done` pour A, aucun signal résiduel au prochain appel. Rejouer aussi les cas `gather`, tâche détachée de la cible, signal tardif et arrêt d’un `__repr__`.

### A3 · P1 · Une cellule peut être annoncée en cours, non ciblable, puis s’exécuter plus tard — reproduit `busy` et `repr`

- `busy` : A = `time.sleep(8)` avec `timeout=1`. B = `print('MAYBE')` avec `timeout=1`. B reçoit **succès**, `details.background = {cell: null, waitedMs: 1000}` et `[The cell is still running after 1.0 s; it continues in the background. ...]`. Aucun numéro. `stop_cell=3` répond `Cell 3 is not running ...` ; **3 était une supposition**, justement parce que l’outil n’a rien fourni. Après `stop_cell=2` avec `print('last!')`, le nouveau code tourne en cellule 3 ; B s’exécute ensuite comme **cellule 4** et son réveil contient `MAYBE`. Un appel à effet de bord peut donc partir après qu’on l’a cru refusé ou relancé. L’ordre précis est sensible à l’ordonnancement.
- `repr` : un `__repr__` dort 8 s, première attente 1 s ; B a `timeout=6`, supérieur à la garde de 5 s. Pas de `KernelBusy` : après 6 s, B est annoncée en arrière-plan sans numéro, finit vers 7 s. La garde ne voit pas tout le temps durant lequel la boucle est indisponible.

**Cause** : la garde `R/repl.py:274–319,1940–1942` parque la requête sur un thread avant `_handle_execute`, qui seul attribue le numéro (`:807–815`). `cells` (`:1914–1922`) ne connaît pas les demandes en admission. Le timeout Rust commence après envoi, avant admission (`M/requests.rs:517–565`). `query_cell_number` interroge une fois, avec 1 s limitée à l’attente de réponse après écriture (`M/mod.rs:554–573`). Plus tard, `stop_cell` ne sait cibler que les numéros. Dans `repr`, `_run_guarded` retire la racine avant le rendu et laisse `_finishing_rid` (`R/repl.py:796–847`) ; `_beside_sync_cell()` ne regarde que `_running_cells`. Une tâche peut aussi ne pas avoir été planifiée au premier contrôle.

**Correction attendue** : représenter explicitement admission, exécution, finalisation et fin. Réserver une identité stable **avant** de promettre le détachement (y compris les requêtes en admission), ou rendre un refus définitif qui interdit toute exécution ultérieure. `stop_cell` doit pouvoir annuler une requête encore en attente. Ne pas ajouter aveuglément une trame `started` qui casserait les tests d’ordre/IDs dupliqués ; faire évoluer `cells` ou convenir d’un identifiant en amont. Borner le chemin d’envoi et éviter N requêtes `cells` pour N candidats (`M/mod.rs:779–792`).

**Acceptation** : tester `timeout=1` et `6`, blocage plus court/long que la garde, sortie du blocage pendant l’admission, `repr` lent, arrivée de `done` pendant la requête `cells`. Jamais une tâche incontrôlable, jamais de code après un refus terminal ou un arrêt confirmé. Le cas actuel `busy_then_stop` attend la garde par défaut et ne couvre pas ce croisement.

### A4 · P1 (parité Prime) · Le steering est présent mais ne détache pas la cellule — reproduit `steer`

La justification « pas de steering local » du précédent bilan est fausse. `ACP/mod.rs:480` route `_unharnessed/session/steer` vers `ACP/steer.rs:23–105` ; `entry.session.agent().steer(message)` alimente bien la file (`crates/uh-agent/src/agent.rs:1045`). Il existe même des scénarios TUI dans `scripts/unharnessed-tui-live-e2e.py:686–708`. **Ce qui manque est la liaison à l’attente du kernel.**

Essai ACP : attendre le fichier témoin écrit au début d’une cellule puis envoyer un steer au tour 1 durant `await asyncio.sleep(7)`. Accusé `{}` à ~0,00 s (arrondi au centième) ; outil `completed` et réponse du tour seulement **~7,0 s** plus tard. Ni résultat intermédiaire ni poursuite immédiate avec le nouveau message. C’est conforme au contrat local actuel de lecture avant le prochain appel modèle, mais pas à la réactivité supplémentaire visée chez Prime. `M/requests.rs:523–534` ne sélectionne que `result_rx` et le délai. Comparer [Prime `cell_wake.rs:11–25`](https://github.com/PrimeIntellect-ai/prime-agent/blob/e529ddb71d48505a391db900e0b2f7cedc4ed30a/crates/pa-core/src/kernel/cell_wake.rs#L11-L25) et [l’attente `requests.rs:598–656`](https://github.com/PrimeIntellect-ai/prime-agent/blob/e529ddb71d48505a391db900e0b2f7cedc4ed30a/crates/pa-core/src/kernel/manager/requests.rs#L598-L656).

**À faire si parité complète souhaitée** : une notification par session et un prédicat « message encore en attente » après abonnement, pour ne pas rater un steer arrivé pendant le démarrage. Donner priorité à `done` si déjà prêt ; marquer la raison « nouveau message », pas une fausse expiration de 60 s. Une fin ordinaire de cellule ne doit pas détacher en cascade. Garder les opérations internes hors de ce mécanisme. Test : l’agent peut traiter le message avant la fin des 7 s, la cellule termine une fois, pas de message consommé ou dupliqué par le manager.

### A5 · P2 · Contrat de l’outil et annulation de session — en partie confirmé

- **Le modèle a bien les arguments** sur le parcours réel. `S/engine.rs:358–362`, `S/runtime_wiring.rs:158–176,205–224`, `T/ipython.rs:486–563,753–809`. La version de base du schéma `ipython_tool_schema()` ne contient que `code`, le provisioner réel sélectionne l’autre. Ne pas conclure à une absence sur le seul golden. `ExecutionMode::Sequential` règle les appels de premier plan et n’empêche pas le chevauchement avec du travail détaché.
- `min`, `normal`, `max` sur `await asyncio.sleep(185)` puis arrêt par numéro : `is still running after 1.0 s`, `after 60 s`, `after 180 s` ; `finished` après `Stopped cell 2.`. Mesure fonctionnelle, pas promesse d’un délai mural strict : installation, file, écriture et résolution du numéro s’ajoutent. Pas besoin de refaire le parseur. Le schéma ne donne pas le minimum de 1, ni le risque de relance et perte d’état de `stop_cell`. Le code convertit et borne certains types que le schéma `integer` n’annonce pas. Clarifier dans les descriptions sans gonfler `core.md`. Si l’on ajoute `minimum/maximum`, ne pas changer par accident le comportement de normalisation déjà validé. Prime expose aussi un réglage utilisateur `python_cell_timeout_ms` (0 désactive) ; **optionnel**, non requis par la ligne 3 de la capture. L’ID numérique local est un choix acceptable face à la chaîne de Prime s’il est stable et toujours fourni.
- `cancel` : après fin du tour ACP (`end_turn`) à environ 60 s, envoi de `session/cancel` pendant les dernières secondes d’une cellule de 64 s. Réponse de l’agent en deux tours : `['ok', 'spare']` ; la fin le réveille encore. `ACP/mod.rs:527–556` ignore la notification sans `prompt_task`. Le relais de l’appel est lui-même désarmé dès son retour (`S/tool_bridge.rs:81–98`). Prime dispose d’un [arrêt des seules détachées](https://github.com/PrimeIntellect-ai/prime-agent/blob/e529ddb71d48505a391db900e0b2f7cedc4ed30a/crates/pa-core/src/kernel/manager/mod.rs#L694-L721). **Décision produit** : `session/cancel` est-il limité au tour ou doit-il aussi arrêter le travail d’arrière-plan ? Ne pas casser les attentes de `bash()` ni tuer une cellule sur un simple steer. Si le stop au repos est voulu, fournir un contrôle explicite, un état visible et une règle pour ses notifications. `S/wakes.rs:231–240` ne traite explicitement que `bash` après objectif achevé ; vérifier aussi la file des cellules dans ce cas. L’affichage VS Code de `details.background` n’est pas évalué visuellement ici ; F5 pour un changement visuel isolé.

## 3. B — Livraison des résultats et contexte

### B1 · P1 · Budget de 30 000 réappliqué à chaque cellule, plus répétition du préfixe — reproduit `budget`

`README.md:88–89` promet au plus 30 000 caractères au total. `T/ipython_view.rs:338–364` répartit bien une enveloppe entre les flux **d’une cellule**. Mais `T/ipython.rs:646–661` formate le résultat courant puis concatène autant de `background_cell_report` que de résultats en file ; chacun rappelle `format_execute_text` avec une enveloppe neuve (`:390–412`). Les marqueurs, séparateurs et notes sont ajoutés hors enveloppe. Les réveils peuvent aussi grouper plusieurs rapports (`S/wakes.rs:300–322`).

| Appel | Charge | Longueur du texte d’un `toolResult` mesuré |
|---|---|---:|
| A | `A` × 75 000, pause 2,6 s, `TAIL_A`, attente 1 s | 30 306 |
| B | `B` × 75 000, pause 2,1 s, `TAIL_B`, attente 1 s | 30 306 |
| C | pause 2 s, `C` × 75 000 ; reçoit les fins de A et B | **90 296** |

C remonte à nouveau une partie déjà vue de A et B. La notification terminale n’est pas nécessairement livrée deux fois ; **le texte déjà affiché** l’est. `scripts/unharnessed-cells-e2e.py:107–119` impose même `started\nslept\n` dans le petit rapport final. Ne pas modifier ce test pour le faire passer.

**Correction attendue** : calculer le budget au niveau du contenu final transmis, avant concaténation. Réserver les statuts, numéros, erreurs, indications d’arrêt/redémarrage et renvois `_out`, puis répartir le solde. Pour un gros préfixe déjà montré, transmettre la nouveauté et une référence, en gardant le comportement court déjà testé. Pour un lot de réveils, borner la taille du lot et différer le reste plutôt que de perdre des résultats. Définir si les marqueurs sont inclus : si la promesse reste « au plus », les compter. Ne jamais couper aveuglément le dernier bloc après rendu : cela effacerait précisément l’erreur tardive recherchée.

**Acceptation** : `budget` conserve les identités de A/B/C, leurs fins et les pointeurs nécessaires, sans tripler l’enveloppe. Rejouer avec stderr, erreurs et deux fins volumineuses à l’arrêt du tour. Distinguer le texte pour le modèle de `details` pour l’UI ; les gros champs `details.error` et `details.stdout` ne sont pas inclus dans les longueurs ci-dessus.

### B2 · P1 · Images de cellules détachées perdues, dans les deux parcours — reproduit `media`

Même PNG de contrôle émis par le pont `rlm.repl.emit`, sans dépendre d’un fournisseur multimodal :

```text
cellule 2, immédiate         → blocs ['text', 'image']
cellule 3, fin pendant 4     → ['text'] « [Cell 3 ended in the background after 1.7 s] »
cellule 5, après le tour     → custom background_cell_completion, texte seul, details {cell:5,status:ok}
```

Le kernel ne l’a pas rejeté. `M/events.rs:167–195` capture l’attachment ; `M/execution.rs:230–245` et `S/runtime_wiring.rs:241–273` le relaient. La branche initiale détachée n’en retourne aucun (`M/mod.rs:174–199`, compréhensible pour éviter un doublon). Mais `T/ipython.rs:656–672` n’ajoute que les images de `r`, **pas celles de `ended`**. Au réveil, `S/wakes.rs:300–317` et `S/messages.rs:208–224` n’acceptent qu’une chaîne. `_out` n’a aucun champ de récupération média. Les diffs ne sont pas non plus repris par `convert_execute_result` ; vérifier le comportement antérieur séparément avant de parler de régression des diffs.

**Correction attendue** : conserver les blocs acceptés dans le résultat terminal, liés à leur cellule, soit via la réponse suivante, soit via une ligne de session à blocs. Fallback explicite et récupérable si le client ne sait pas les rendre ; ne pas injecter du base64 brut dans le texte. Préserver les limites de poids et MIME. Vérifier une image produite avant et une après le détachement, les deux modes de livraison, le rechargement et l’absence de doublons. Ne pas attendre que le pilote « faux provider » interprète l’image : contrôler les blocs.

### B3 · P1 · Fenêtre de fin sans travail visible — risque identifié par lecture, pas de perte observée dans les suites vertes

`M/execution.rs:163–175,248–258` ôte la cellule de `active_executions` **avant** de publier le résultat via le canal. Une autre tâche (`M/requests.rs:570–631`) en a encore besoin avant d’appeler le sink. Ce sink empile et notifie ensuite (`K/provisioner.rs:232–258`). Or `M/mod.rs:759–765` ne compte que les handles bash et les détachées encore actives. Après avoir vidé la file, `S/wakes.rs:361–387` peut conclure qu’il n’y a plus de travail et sortir de `-p` avant la notification. `has_background_cells()` existe (`K/provisioner.rs:275`) mais ne couvre pas l’entre-deux, même si on l’ajoutait seul. Un `notify_one()` ne rattrape pas une boucle déjà sortie. Les tests heureux ne prouvent pas l’« exactement une fois » face à cet interclassement.

**Correction attendue** : compter au niveau de la session les résultats encore dus, dès le détachement jusqu’à la mise en file effective, y compris si le manager est remplacé. Vérifier file et travail en transit dans la décision de sortie, relire la file avant de conclure, ne décrémenter qu’après publication ou abandon explicite. S’inspirer de [Prime `pending_detached_completions.acquire()`](https://github.com/PrimeIntellect-ai/prime-agent/blob/e529ddb71d48505a391db900e0b2f7cedc4ed30a/crates/pa-core/src/kernel/manager/requests.rs#L668-L671) et [libération après callback](https://github.com/PrimeIntellect-ai/prime-agent/blob/e529ddb71d48505a391db900e0b2f7cedc4ed30a/crates/pa-core/src/kernel/manager/requests.rs#L751-L765). Ne pas attendre sous un verrou pris par le callback.

**Validation à ajouter** : synchroniser la fin avec la frontière de tour, puis avec remplacement du manager, arrêt utilisateur, résultat d’erreur et plusieurs fins simultanées. Compter par identifiant les livraisons terminales `outil + wake` : une, sauf abandon demandé et documenté. Vérifier qu’aucune attente éternelle n’est introduite si l’agent est détruit.

### B4 · P2 · Provenance du réveil et câblage des mises à jour — lecture

- `S/messages.rs:208–224,358–381` : la fin détachée devient un message utilisateur au niveau du modèle, avec un en-tête lisible mais le texte brut de Python, alors que le chemin normal est un résultat d’outil. Cela change la provenance de données qui peuvent provenir d’un fichier ou d’une commande. Préserver si possible un bloc de résultat identifié ; à défaut signaler et délimiter explicitement les données non fiables, en conservant la compatibilité des fournisseurs. Ce constat est structurel, pas un test de comportement d’un LLM.
- `T/ipython.rs:619–639` construit `on_stream`, mais `S/runtime_wiring.rs:202–218` ne le transmet pas à `ExecuteOptions`. La présence du callback dans le manager ne prouve donc pas le streaming incrémental par le vrai provisioner. **Pas** une des huit exigences, ni une régression attribuée sans preuve. Ne pas confondre aperçu rendu lors du détachement et diffusion en direct. Si on le branche, vérifier absence de preview après détachement, de duplication dans le contexte et de rétention des callbacks.

## 4. C — Longues sorties et `_out` comme mémoire externe

### C1 · P1 · La fin a parfois disparu avant même d’arriver au rendu — reproduit `ctx`

La fenêtre Rust `HeadTailBuffer` (`M/requests.rs:60–193`) compte les caractères et conserve environ 75 %/25 % de 65 536 pour stdout/stderr attribués, puis `T/ipython_view.rs` compose la vue du modèle. La mesure sur un gros `print` et le test `long_output` sont bien positifs. **Ce n’est pas le seul plafond de la chaîne.**

| Entrée de la sonde | Ce qui reste après l’appel | Lieu de la perte |
|---|---|---|
| `'BEGIN' + 'x'*1100000 + 'FINAL'` | Aucun `FINAL`, ni dans le texte présenté ni dans `_out[-1].result` ; longueur 1 048 625, suffixe `result truncated at 1048576 characters` | `R/repl.py:690–693,835–854` fixe le préfixe **avant** `outputs.finish` et avant `M/execution.rs:198–205`. `_` peut encore contenir la valeur un temps ; le journal de son `repr` n’est pas complet. |
| `raise ValueError('x'*1100000+'FINAL')` | Même perte dans `_out[-1].error` (1 048 713 caractères) ; suffixe « result truncated » sur une erreur | `R/repl.py:696–739,863–871` tronque chaque ligne par la tête avant de sélectionner les dernières entrées. |
| `print('first'+'x'*5000000+'last')` | **Début et fin présents**. Vue : `4,970,010 characters omitted; read them from _out[6].stdout`. Dans `_out[6].stdout`, **805 706 ont été jetés** ; longueur 4 194 403 incluant le marqueur. | La limite `R/outputs.py:17–21,42–82` est légitime. Le renvoi inconditionnel `T/ipython_view.rs:181–190` et `T/ipython.rs:366–384` promet une récupération impossible en intégralité. |
| `os.write(1,b'BEGIN'+b'x'*80000+b'FINAL')` | `background output (unattributed)`, `BEGIN` mais pas `FINAL`, `background output truncated at 65536 chars` ; `_out[-1].stdout` vide. | `R/repl.py:432–465` émet `id:null` à juste titre. `M/events.rs:199–242` conserve encore uniquement le début par `append_truncated`. La vue à priorité de fin ne récupère pas les octets déjà écartés. |

**À corriger** :

1. Distinguer une borne de transport, une borne de rétention Python et une borne d’affichage. Garder si possible le `repr` et la trace originaux dans un tampon Python borné. Préserver les deux extrémités, y compris d’une exception sur une seule immense ligne, dans la représentation envoyée au host. Ne pas supprimer les protections de taille JSON/Unicode. Si l’on modifie la forme des événements, garder la compatibilité des lecteurs et le budget maximum par ligne.
2. Indiquer explicitement si la partie masquée est **lisible**, **partiellement conservée**, **évincée** ou **non attribuée**. Pour les appels détachés, préférer une formulation « extrait borné, si encore disponible » plutôt que « keeps all of it ». Rendre consultable le nombre de caractères perdus sans parser le texte du marqueur. Ne pas confondre caractères normalisés, caractères bruts et octets.
3. Passer aussi le tampon `pending_background_output` et celui de l’appel actif au principe début/fin, **sans attribuer un fd brut à la cellule active**. `R/repl.md:14–20,59–65` a raison sur ce point. Traiter les flux réellement non attribués comme un canal séparé. Si la ligne de la capture se limite strictement aux deux flux Python attribués, ceux-ci sont effectivement améliorés ; les lignes ci-dessus précisent les limites supplémentaires.
4. Rectifier `README.md:87–88` (« Everything », « at most », « MiB » vs caractères), `R/repl.md:66–70,126–134` et les notes après décision. Accepter une borne honnête ; ne pas conserver des sorties sans limite.

**Acceptation** : un repère distinct aux deux bouts de chacun des cinq types de sortie, dont emoji et caractères accentués ; tests juste avant/après les plafonds, flux mélangés et gros résultat détaché. La fin de l’erreur reste visible. Une extraction par `_out` annoncée comme totale doit réellement marcher.

### C2 · P1 · Une trame transmise peut manquer de `_out` — reproduit `intr`

Extension du scénario existant `scripts/unharnessed-runtime-e2e.py:154–194`. Forcer une écriture courte de 4 096 octets du premier bloc de `print('y' * 200000, end='', flush=True)`, puis l’interruption ciblée avec la même technique que le test. Lire le journal depuis la cellule suivante :

```text
win False wire 65536 out (0, 'error')
win True  wire 65536 out (0, 'error')
```

La trame est **bien complète**, pas de `JSONDecodeError`. `R/repl.py:145–193` protège l’écriture, puis le démasquage/rejeu peut lever avant le retour de `_send`. `_TaggedWriter.write` (`:496–512`) n’écrit dans `outputs` qu’**après la boucle entière**. Donc un bloc déjà livré n’est jamais enregistré. Un simple `outputs.write` après chaque `_send` ne suffit pas sur la trame interrompue ; enregistrer tout le texte avant la boucle serait aussi faux, car 134 464 caractères n’ont jamais été transmis.

**Correction attendue** : faire correspondre validation du bloc et journalisation dans la même section protégée avant rejeu, uniquement pour une écriture réussie ; définir la politique en cas d’`OSError`, éviter les inversions de verrous. Vérifier `stdout` et `stderr`, interruption au premier puis à un bloc ultérieur, POSIX et repli. Conserver les tests de trame atomique et de prochaine cellule intacte. Tester Windows réel avant d’affirmer la parité Windows : `win True` simule seulement l’absence de `pthread_*`.

### C3 · P1 · Une séquence terminal incomplète peut cacher toute la suite — reproduit `ctx` / `osc.out`

`print('first\x1b]unfinished\ncritical last line')` ne renvoie au modèle que `first` (5 caractères), sans indication de perte, malgré un résultat minuscule. `repr(_out[-1].stdout)` contient la dernière ligne. `T/ipython_view.rs:108–119` avale tout jusqu’à BEL ou ST, y compris les lignes suivantes quand il n’y a jamais de terminaison. Le rendu s’applique même sous le budget ; une vraie coupure Rust peut elle-même scinder une séquence. La conservation des petites sorties n’est donc pas universelle.

**Correction attendue** : ne consommer que les séquences reconnues et terminées, borner la recherche et rendre inoffensives les commandes non terminées sans avaler le texte suivant. Vérifier aussi un CSI incomplet, une coupure à la frontière tête/fin, OSC 8 valide, CRLF et les barres de progression. `collapse_repeated_lines` (`:140–149`) utilise `line.len()` en **octets**, pas en caractères ; le seuil de 64 annoncé pour les économies de caractères n’est pas strictement celui-là. Les comptes d’omission après compression ne sont pas forcément des offsets utilisables dans la sortie brute.

### C4 · P2 · Journal masqué, clé réutilisée et concurrence — deux cas reproduits, le reste par lecture

- **`ctx` / `rebind.out`** : `_out=7`, gros `print`, puis `_out[-1].stdout[-4:]` → `TypeError: 'int' object is not subscriptable`. La vue avait pourtant indiqué `_out[3].stdout`. `R/repl.py:817` utilise `setdefault` : la suppression est réparée, la réaffectation non. Définir `_out` comme nom réservé, ou fournir une autre voie stable et ne pas émettre de pointeur invalide. Ne pas écraser arbitrairement une variable utilisateur sans contrat.
- **`reuse`**, protocole direct : une cellule 4 crée une tâche tardive. Après son `done`, envoi d’une nouvelle cellule 5 avec le même `id='c4'`. Le journal donne `('', 'from earlier\nactual\n')` au lieu d’attribuer `from earlier` à 4. `_current_cell` est une chaîne réutilisée, `R/outputs.py:133–151` réaffecte `_by_request[id]` et `:174–176` peut ensuite supprimer la nouvelle association en évinçant l’ancienne. `R/repl.py:1930–1939` refuse les doublons en vol, pas après `done`. Le manager Rust crée un UUID par demande ; ce n’est **pas** un défaut fréquent sur ce parcours. Utiliser une identité de cellule non réutilisable dans le contexte du journal, ou documenter et imposer l’unicité sur toute la durée de vie du kernel. Traiter aussi l’ambiguïté des événements tardifs du protocole.
- **Lecture** : `R/outputs.py:73–82,100–106,179–195` effectue des lectures/mutations de texte sans le verrou des écritures et le retour par index négatif relit le dictionnaire après déverrouillage. Les écritures avec contexte propagé dans `asyncio.to_thread` peuvent se croiser avec la lecture ou l’éviction. `_BoundedText` accumule en outre un élément par petit fragment ; 32 Mi **caractères** ne sont pas une borne mémoire en octets, et `text()` réassemble le tail. Tester lectures/écritures croisées, très nombreux petits fragments et éviction avec des cellules encore actives avant d’optimiser. Un alias explicite de `CellOutput` n’est pas l’alias de `LOG` : vérifier les snapshots si on veut interdire d’y copier les sorties pointées.
- **Lecture** : l’historique peut être non contigu (éviction préférentielle des terminées). `R/outputs.py:166–195,219–227` dit parfois qu’une plage est conservée alors qu’elle a des trous. `_out[-1]` est la dernière **autre cellule démarrée** encore conservée, pas nécessairement la dernière fin. `get(-1)` ne suit pas la même sémantique que l’opérateur `[]`. Le bootstrap est visible dans l’historique ; ne pas hardcoder 2 comme première cellule hors des scénarios contrôlés.

### Ce que vaut réellement la mesure « −86 % »

J’ai recompté les huit paires `*.before.txt` / `*.after.txt` archivées par le précédent agent (`bench-view-2`), `cl100k_base`, en lisant les **octets** puis en décodant pour ne pas convertir `\r` en `\n`. Ce n’est pas un nouveau benchmark de deux commits. Total confirmé **333 131 → 46 803** (−86,0 %). Une seule très grosse exception pèse **239 046** tokens avant et **17 555** après, soit 71,8 % de la base initiale. Les sept autres : **94 085 → 29 248** (−68,9 %). `small print` : 2 → 2. C’est une bonne réduction sur ce corpus synthétique, pas une garantie par session ni une accélération du code Python.

Le banc `bench_view.py` compare des binaires release/debug, additionne le premier `toolResult` de chaque cas et ne prend pas en compte l’accumulation des réveils ou le coût des relectures. Pour la suite : conserver le corpus et les versions dans une trace durable, inclure `budget`, une sortie à forte densité en tokens et les requêtes de récupération. Ne pas confondre plafond de caractères, tokens, taille du JSON et mémoire résidente.

## 5. D — Snapshots, numérotation et cycle de vie

### D1 · P1 · Les erreurs de compilation peuvent faire réutiliser un numéro — reproduit `lost`, `snaps` et `ctx`

`R/repl.py:810–815` incrémente et enregistre le numéro **avant** compilation. Si elle lève, le backstop `:1656–1677` termine bien `_out` mais envoie `done` **sans `cell`**, contrairement au contrat `R/repl.md:87–89`. `S/runtime_wiring.rs:221–223` n’appelle alors pas `note_cell` ; `K/provisioner.rs:214–217,755–757` ne peut pas relever la base. La trace d’erreur, elle, contient déjà le numéro.

```text
SyntaxError <cell-2> ; details.cell absent
SyntaxError <cell-3> ; details.cell absent
fermeture forcée du seul processus enfant de test ; Kernel has been shut down
nouveau kernel sans snapshot (--no-session) ; details.cell=2 ; new [1, 2]
```

Même sans perte de processus, `_out[10]` est bien présent dans `ctx` malgré l’absence de numéro sur le résultat de compilation. L’E2E existant ne vérifie que la présence de l’erreur dans `_out`. Le cas `stop_ignored` numérote correctement après redémarrage quand la cellule détachée avait déjà son numéro : il ne couvre pas ce cas.

**Correction attendue** : une seule finalisation par `execute` numéroté, avec son numéro aussi sur échec de compilation, post-traitement et interruption. Ne pas attribuer rétroactivement un numéro de cellule exécutée à un refus sans admission. Déplacer la réservation côté session si possible (A3). Ne pas dépendre exclusivement du prochain snapshot pour ce que la conversation a déjà vu. Tester `lost`, syntaxe fautive puis redémarrage, reprise avec snapshot plus ancien, réparation interne du même manager et absence d’état enregistré. `R/repl.md:121–124` promet aujourd’hui plus que ce qui est garanti.

### D2 · P1 · Le compteur interne peut invalider un snapshot pourtant accepté — reproduit `snaps`, protocole direct

Processus propre, `x=None`, `snapshot(max_variable_bytes=4)` puis nouveau processus et `restore` avec le même plafond :

```text
snapshot status=ok saved=['x'] skipped=[] bytes=90
restore status=error reason='load failed: snapshot record exceeds the per-variable byte cap'
```

`None` tient dans la limite. `R/repl.py:1057–1064` vérifie uniquement `max_bytes` sur `pickle.dumps(_cell_counter)`. Le lecteur `:935–936` rejette toute entrée dépassant `max_variable_bytes`, ce qui rend le **fichier entier** illisible. Le protocole accepte les petits plafonds `:1517–1523`. Impact réduit avec les plafonds par défaut mais violation déterministe de l’aller-retour. En outre, si le compteur n’entre pas dans le budget total, il est omis : la reprise d’une nouvelle session ne peut plus promettre la continuité sur la seule foi de ce fichier.

**Correction attendue** : vérifier les deux plafonds pour chaque enregistrement, y compris interne ; à défaut préférer une métadonnée bornée hors des blobs utilisateurs, compatible avec les anciens formats. Ne jamais sacrifier les noms utilisateur ni prétendre que le compteur a été enregistré si ce n’est pas vrai. Envisager une lecture tolérante de l’ancien enregistrement interne trop grand sans affaiblir les contrôles des blobs utilisateur. Cas limites : 0/4/5, changement de taille de l’entier, budget total exact, snapshot sans compteur, compteur invalide, namespace vide et numéro supérieur fourni par le host.

### D3 · P2 · Cohérence des snapshots pendant une exécution — reproduit `state` sur protocole direct uniquement

Envoyer `execute` qui fait `x='half'; await asyncio.sleep(1); x='finished'`, puis `snapshot` à ~0,2 s. Réponse `status=ok, background=False`. Après fin de la cellule et reprise du fichier dans un processus neuf, `x == 'half'`. Ce n’est pas surprenant pour un instantané en cours de calcul ; c’est **l’absence d’indication que le namespace peut encore changer** qui pose problème si un client se fie à ce champ. `R/repl.py:1772–1786` crée une tâche indépendante pour `execute`, mais traite `snapshot/restore/list_names` dans le dispatcher ; `_user_background_work` (`:1470–1504`) regarde les coroutines étrangères, pas explicitement les cellules actives encapsulées dans `_run_codes`.

Le parcours Rust protège normalement ces opérations par `Admission::Exclusive` et refuse les requêtes internes pendant un détachement (`M/requests.rs:250–277`, `M/execution.rs:56–127`). **Ne pas présenter cette preuve comme une corruption démontrée depuis l’outil du modèle.** Pour le protocole public, choisir : refuser ou sérialiser les mutations d’état concurrentes, ou au minimum indiquer `background=True` quand une cellule peut encore modifier l’état. `restore` pendant un `await` demande une règle plus stricte qu’une simple lecture. Tester également fermeture avec plusieurs détachées (`M/snapshot.rs:497–544`), les notes de reprise et la non-réutilisation d’une capture périmée.

### D4 · Validé et à préserver · Fichiers, locks, références vivantes et E/S

- `R/repl.py:1277–1318,1332–1370` : interception de `_create_filehandle` ; pour un chemin, stub **fermé** avec nom/mode, pas de réouverture destructive. Pour un fd entier, `UnpicklingError` isolée au nom ; flux standards traités à part. `R/bash.py:1010–1015` refuse de sérialiser un `BashHandle`. Les hooks `_create_lock`, `_create_rlock`, `_create_function` n’ont pas été sacrifiés. Garder le contrat de restauration best effort et les tests existants qui interceptent `dill.loads`.
- `runtime` vérifie `w`, `w+`, `x` supprimé, pipe refusé et objet voisin récupéré, boucle asyncio opérationnelle. `snaps` ajoute deux cycles sur trois processus, un contenu du fichier modifié **après** sauvegarde et un objet imbriqué : `b'precious1'`, `b'precious2'`. À chaque tour : `(False, True, True, True, True, True, True, 42)` = verrou non possédé par le thread principal, acquisition depuis un autre thread, deux handles fermés, acquisition du verrou imbriqué par un autre thread, alias du journal et fonction retrouvant le singleton courant, variable 42. Une simple réacquisition du `RLock` depuis le même thread ne suffirait pas comme preuve.
- **Durcissement par lecture** : patch global des helpers privés de dill pendant la restauration. Le `finally` restaure les originaux mais un changement de version ou une désérialisation simultanée dans un autre thread mérite un test. Si `_create_filehandle` n’est pas callable, le hook est silencieusement sauté ; vérifier les versions supportées, échouer prudemment si la protection ne peut pas être garantie. [Prime utilise un `GuardedUnpickler` local](https://github.com/PrimeIntellect-ai/prime-agent/blob/e529ddb71d48505a391db900e0b2f7cedc4ed30a/prime-agent-runtime/src/rlm/repl.py#L1319-L1334). Ne pas supprimer le traitement local des verrous et des fonctions pour l’imiter. Ceci protège des réouvertures involontaires par le mécanisme de dill ; **ce n’est pas une garantie de sûreté pour des pickles non fiables**.
- `R/repl.py:2017–2062,2128–2130` : attente de mort du propriétaire sur kqueue/pidfd, sinon repli par sondage toutes les 30 s. Test de sortie en moins de 0,5 s vert sur ce Mac, pas une borne pour le fallback ni une preuve Linux. `M/startup.rs:266–274` protège la transition `Starting → Running` par génération, `M/repair.rs:233–242,292–305` nettoie le mémo et masque l’état transitoire `discarding`. Les changements existent. `M/startup.rs:469–486` sépare toutefois la vérification de génération, celle de `discarding` et la mutation de l’état en plusieurs prises de verrou. Examiner une sortie de l’ancien enfant entre ces étapes et une reprise ; **pas de course reproduite**. Ne pas engager une réécriture complète du cycle de vie sans preuve.
- `M/mod.rs:1169` et `R/repl.py:1680–1717` : voie MCP séparée. Ne pas conclure de sa présence qu’elle est utilisée par toutes les surfaces ; pas de serveur MCP réel testé. Les propriétés de compatibilité de module (`R/repl.py:2146–2207`) sont des vues de l’ancien état mono-cellule, pas un modèle à utiliser pour du nouveau code concurrent.

## 6. Ordre conseillé pour les corrections

1. [ ] **Bloquer les pertes de travail (A1–A2)**. Partir des deux scénarios positifs `target-ok` et `stop_ignored` et des deux contre-exemples. Vérifier la cible, la cellule voisine, sa tâche fille, le namespace et le champ `kernelRestarted` ; pas seulement la présence de `Stopped` dans du texte.
2. [ ] **Stabiliser l’identité et les transitions (A3, D1, D2)** : admission, attente, numéro, fin, erreur, restauration et redémarrage. `stop_cell` doit viser la même unité de travail que celle annoncée. Éviter les changements incompatibles du protocole v3. Traiter le compteur de snapshot à part, petit correctif indépendant.
3. [ ] **Fiabiliser la livraison (B2–B3)** : pas de fin oubliée à la frontière de tour, pas de média silencieusement perdu, pas de double envoi. Puis brancher le steering A4 et décider du comportement d’annulation A5.
4. [ ] **Rendre vraie la promesse de contexte (B1, C1–C4)** : une enveloppe par réponse ou lot, un texte récupérable cohérent, des pertes annoncées et des fins lisibles. Vérifier aussi les cas ordinaires : pas de nouvelle verbosité systématique ni de surcharge du prompt.
5. [ ] **Consolider D3–D4 et les contrats** : tests de reprise, plateforme réelle si disponible, cohérence des docs, garder les apports locaux. B4 et les fonctionnalités visuelles sont distincts des corrections bloquantes.
6. [ ] **Avant intégration** : relancer les quatre suites, les sondes du périmètre corrigé et les validations du dépôt. Garder les sorties avant/après. Suivre `AGENTS.md` ; ne pas modifier un test existant pour masquer un changement. Ce rapport n’autorise ni un commit ni le nettoyage de changements de l’utilisateur.

## 7. Trace de vérification rejouable

Commandes depuis la racine du dépôt. Outils requis : toolchain Rust du projet, Python 3, `uv` et le venv du runtime avec dill. Si les dépendances Cargo ne sont pas en cache, préparer d’abord le projet suivant son installation normale. `--offline` ci-dessous ne concerne que Cargo. Les scripts créent des HOME et environnements isolés ; prévoir du disque pour les venv. Les tests sont des scénarios de comportement, pas des tests visuels.

```bash
cargo build --offline --locked -p uh-cli --bin unharnessed
export UNHARNESSED_BIN="$PWD/target/debug/unharnessed"
export UNHARNESSED_KERNEL_PYTHON="$PWD/unharnessed-runtime/.venv/bin/python"
D=$(mktemp -d "${TMPDIR:-/tmp}/audit-repl.XXXXXX")
python3 scripts/unharnessed-cells-e2e.py "$D/cells"
python3 scripts/unharnessed-runtime-e2e.py "$D/runtime"
python3 scripts/unharnessed-wakes-e2e.py "$D/wakes"
python3 scripts/unharnessed-kernel-restore-e2e.py "$D/kernel-restore"
```

**Sur le binaire reconstruit** : build code 0 en 22,61 s ; `cells` 11/11 (~34 s), `runtime` 22/22 (~10 s, exécutable Python direct), `wakes` 14/14 (~68 s), `kernel-restore` 15/15 (~152 s). **62 vérifications positives**, pas « 62 preuves que le portage est complet ». Les scénarios complémentaires sont à part. `git diff --check` propre pour les fichiers suivis. Pas de nouveau `cargo test --workspace`, de couverture Windows native, ni de requalification des échecs antérieurs par cet audit ; ne pas reprendre leur statut comme résultat d’une nouvelle exécution.

SHA-256 local du binaire debug : `02393089deabcc27559fae45d2767af34336db12ec9ac14f13ee5383f0eeb525` (identification de la trace, pas une exigence de build reproductible). Les traces brutes temporaires sont dans `/var/folders/j8/r3xg71dn0v3ch77_ptxd76r40000gn/T/audit-repl-xdtq78av` : `rebuilt/` pour les quatre suites et `replay/` pour les sondes regroupées. Le dossier temporaire peut disparaître ; les venv/HOME jetables ne sont pas nécessaires à la lecture des traces. Les résultats essentiels, le pilote et les sorties sont donc conservés **dans ce document**.

<details>
<summary>Sorties des quatre commandes après reconstruction</summary>

```text
$ python3 scripts/unharnessed-cells-e2e.py "$D/cells"
PASS  a long output keeps its head and tail and names _out[N].stdout
PASS  _out keeps the whole output for the next cell
PASS  a cell past its wait returns its output so far and continues
PASS  a new cell runs beside the backgrounded one
PASS  the backgrounded cell's result comes with a later call
PASS  -p wakes on a cell that ends in the background
PASS  a cell beside blocking code is refused, naming the holder
PASS  stop_cell stops the holder and runs the code
PASS  stop_cell restarts a kernel whose cell ignores the interrupt
PASS  the restarted kernel numbers its cells after the old kernel's
PASS  ACP starts a turn on a cell that ends in the background

all passed

$ python3 scripts/unharnessed-runtime-e2e.py "$D/runtime"
PASS  an execute's done names its cell number
PASS  _out keeps the whole stdout
PASS  _out keeps a failed cell's traceback
PASS  _out keeps a cell that did not compile
PASS  _out comes back after a cell deleted it
PASS  `cells` names the running cell's number
PASS  a new cell runs beside a cell waiting on an await
PASS  the waiting cell still ends normally
PASS  a new cell beside blocking code is refused after 5 s, naming the holder
PASS  a targeted interrupt stops the blocking cell
PASS  an interrupt mid-frame keeps the frame whole (tear-posix-emit)
PASS  an interrupt mid-frame keeps the frame whole (tear-win-emit)
PASS  an interrupt mid-frame keeps the frame whole (tear-win-print)
PASS  a restore refuses the saved raw fd and revives the rest
PASS  a saved file revives closed, its lock free, the loop alive
PASS  the saved file keeps its content
PASS  an open 'w+' handle and an 'x' handle revive closed, keeping their modes
PASS  the 'w+' file keeps its content and the 'x' file is not created again
PASS  a revived kernel numbers its cells after the saved kernel's
PASS  UNHARNESSED_CELL_BASE starts the numbering
PASS  an inherited blocked SIGINT still interrupts
PASS  the runtime exits within 0.5 s of its owner

all passed

$ python3 scripts/unharnessed-wakes-e2e.py "$D/wakes"
PASS  -p retries a 503
PASS  -p wakes on a background bash() completion
PASS  -p stops waiting at the limit and kills the command
PASS  -p resumes a goal after its backoff
PASS  ACP retries a 503
PASS  ACP starts a wake turn on a background bash() completion
PASS  ACP holds a client prompt until the wake turn settles
PASS  ACP resumes a goal after its backoff
PASS  -p does not wake on a command its own cell killed
PASS  -p does not wake on a command a later cell killed
PASS  ACP wakes on a command the panel stopped
PASS  ACP wakes after the turn that a background command ended during
PASS  -p stops a background command at its timeout and wakes the model
PASS  -p returns an awaited command stopped at its timeout, with the reason

$ python3 scripts/unharnessed-kernel-restore-e2e.py "$D/kernel-restore"
PASS  at-once: a new session tells of no revive
PASS  at-once: the closed session saved its kernel
PASS  at-once: the session loads
PASS  at-once: one notification, restored
INFO  at-once: it came after the session/load answer
INFO  at-once: variables lists the panel got: [['n']]
PASS  late: the session loads
PASS  late: one notification, restored
PASS  late: it comes with the replay, before the session/load answer
INFO  late: variables lists the panel got: []
PASS  empty: a new session tells of no revive
PASS  empty: the closed session saved its kernel
PASS  empty: the session loads
PASS  empty: an empty namespace tells of no revive
PASS  failed: a new session tells of no revive
PASS  failed: the closed session saved its kernel
PASS  failed: the session loads
PASS  failed: one notification, not restored
traces: $TMP_AUDIT/rebuilt/kernel-restore/*.out
```

</details>

<a id="pilote"></a>

### Pilote des 19 scénarios complémentaires

Ce pilote est **un observateur**, pas un test qui prétend que son code de sortie vaut verdict. Les scénarios en défaut sortent eux aussi avec le code 0 si l’observation se déroule bien. Comparer les résultats aux critères des fiches A–D. Les identifiants hardcodés sont ceux du montage de contrôle, pas une API universelle. `lost` ferme le **processus de kernel jetable** par `os._exit(0)` dans une cellule fournie au faux provider ; **ne pas exécuter ce contenu dans son propre REPL de travail**. `intr` manipule uniquement l’écriture de l’enfant de test, comme le scénario existant. Les helpers sont chargés depuis les scripts de confiance du dépôt à cette révision, sans les modifier ; si les délimiteurs de sections changent, adapter uniquement le pilote temporaire.

Extraction du bloc ci-dessous dans `$D/probe.py`, puis exécution. Il est possible de ne lancer qu’un cas, par exemple `python3 "$D/probe.py" target`. `max`, `normal` et `cancel` sont volontairement longs (~180, ~60 et ~66 s hors amorçage). Utiliser un dossier neuf pour les mesures. Les 19 scénarios ont été observés ; le pilote rassemble des commandes initialement distinctes. Les sorties de `snaps` ont été revérifiées après assemblage.

```bash
python3 - "$D/probe.py" <<'PY'
import sys
from pathlib import Path
text = Path('AUDIT-REPL.md').read_text(encoding='utf-8')
source = text.split('<!-- AUDIT-PROBE-'+'BEGIN -->\n```python\n', 1)[1].split('\n```', 1)[0]
Path(sys.argv[1]).write_text(source + '\n', encoding='utf-8')
PY
for c in target child-cli target-ok busy repr lost budget ctx media min steer cancel normal max snaps child intr reuse state; do
  python3 -u "$D/probe.py" "$c" > "$D/$c.log" 2>&1 || { cat "$D/$c.log"; break; }
  cat "$D/$c.log"
done
```

Chaque `$D/<cas>.log` est le relevé court ; les `.out` sous `$D/<cas>/` contiennent les requêtes et réponses comme dans les suites du dépôt. `ctx` crée aussi `rebind.out` et `osc.out`. Les durées, ordres de fins et numéros sur les courses peuvent varier. Pour une confirmation de non-régression, juger les invariants (identité, isolation, contenu, livraison), pas la milliseconde ni le chemin temporaire.

<details>
<summary>Code Python du pilote reproductible (sans changement de fichier du dépôt)</summary>

<!-- AUDIT-PROBE-BEGIN -->
```python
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


if case == "budget":
    one(
        "budget",
        call(
            "import asyncio\nprint('A'*75000+'--a')\nawait asyncio.sleep(2.6)\nprint('TAIL_A')", timeout=1
        ),
        call("print('B'*75000+'--b')\nawait asyncio.sleep(2.1)\nprint('TAIL_B')", timeout=1),
        call("await asyncio.sleep(2)\nprint('C'*75000+'--c')"),
    )
if case == "media":
    image = "from rlm.repl import emit\nemit({'application/vnd.unharnessed.attachment+json':{'mime_type':'image/png', 'data':'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='}})"
    one(
        "media",
        call(image),
        call("import asyncio\nawait asyncio.sleep(1.7)\n" + image, timeout=1),
        call("await asyncio.sleep(1.4)"),
        call("await asyncio.sleep(2)\n" + image, timeout=1),
    )
if case == "busy":
    one(
        "busy",
        call("import time\ntime.sleep(8)", timeout=1),
        call("print('MAYBE')", timeout=1),
        call("print('next!')", stop_cell=3),
        call("print('last!')", stop_cell=2),
    )
if case == "target":
    one(
        "target",
        call("import asyncio,time\nx=42\nawait asyncio.sleep(15)\nprint('from A')", timeout=1),
        call("print('B')\ntime.sleep(8)\nprint('B-finished')", timeout=1),
        call("print('is x here', 'x' in globals())", stop_cell=2),
    )
if case == "ctx":
    one(
        "ctx",
        call("'BEGIN' + 'x'*1100000 + 'FINAL'"),
        call("print(len(_out[-1].result),_out[-1].result[-60:])"),
        call("raise ValueError('x'*1100000 + 'FINAL')"),
        call("print(len(_out[-1].error),_out[-1].error[-60:])"),
        call("print('first'+'x'*5000000+'last')"),
        call("print(len(_out[-1].stdout), _out[-1].stdout[3145728:3145848])"),
        call("import os\nnbytes=os.write(1,b'BEGIN'+b'x'*80000+b'FINAL')"),
        call("print(len(_out[-1].stdout))"),
        call("if True print(42)"),
        call("print([(i,_out[i].status) for i in _out])"),
    )
    one("rebind", call("_out=7"), call("print('x'*95000+'ok')"), call("print(_out[-1].stdout[-4:])"))
    one(
        "osc",
        call(r"print('first\x1b]unfinished\ncritical last line')"),
        call("print(repr(_out[-1].stdout))"),
    )
if case == "target-ok":
    one(
        "target-ok",
        call('import asyncio\nawait asyncio.sleep(3.5)\nprint("A-ok")', timeout=1),
        call('await asyncio.sleep(9)\nprint("B-ok")', timeout=1),
        call("print('after B')", stop_cell=3),
        call('await asyncio.sleep(2)\nprint("states",_out[2].status,_out[3].status)'),
    )
if case in ("min", "max", "normal"):
    kw = {"min": {"timeout": 0}, "max": {"timeout": 181}, "normal": {}}[case]
    one(
        case, call("import asyncio\nawait asyncio.sleep(185)", **kw), call("print('finished')", stop_cell=2)
    )
if case == "child-cli":
    one(
        case,
        call("import asyncio,time\nx=42\nawait asyncio.sleep(15)", timeout=1),
        call(
            "async def child():\n    print('start')\n    time.sleep(2.5)\n    return 'unrelated'\nawait asyncio.create_task(child())",
            timeout=1,
        ),
        call("print('after A',_out[3].status)", stop_cell=2),
        call("await asyncio.sleep(2)\nprint(_out[3].status, _out[3].result)"),
    )
if case == "lost":
    one(
        case,
        call("if True print(42)"),
        call("if True print(43)"),
        call("import os; os._exit(0)"),
        call("print('new', list(_out))"),
    )
if case == "repr":
    one(
        case,
        call(
            "import time\nclass Slow:\n    def __repr__(self):\n        time.sleep(8)\n        return 'slow'\nSlow()",
            timeout=1,
        ),
        call("print('runs')", timeout=6),
    )
if case == "cancel":
    agent = Path("scripts/unharnessed-kernel-restore-e2e.py").read_text()
    exec(agent[agent.index("class Agent:") : agent.index("def first(")])
    a = Agent("cancel", WORK, "import asyncio\nawait asyncio.sleep(64)\nprint('late')")
    a.wait(a.send("initialize", {"protocolVersion": 1, "clientCapabilities": {}}))
    sid = a.wait(a.send("session/new", {"cwd": str(WORK), "mcpServers": []}))["result"]["sessionId"]
    print(
        a.wait(a.send("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "begin"}]}))
    )
    a.listen(0.25)
    line = json.dumps({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": sid}}) + "\n"
    a.out.write("> " + line)
    a.child.stdin.write(line)
    a.child.stdin.flush()
    a.listen(6)
    a.close(sid)
    print(
        "agent",
        [
            u["content"]["text"]
            for f in a.frames
            if (u := f.get("params", {}).get("update", {})).get("sessionUpdate") == "agent_message_chunk"
        ],
    )
if case == "steer":
    agent = Path("scripts/unharnessed-kernel-restore-e2e.py").read_text()
    exec(agent[agent.index("class Agent:") : agent.index("def first(")])
    flag = WORK / "entered"
    flag.unlink(missing_ok=True)
    a = Agent(
        "steer",
        WORK,
        f"import asyncio, pathlib\npathlib.Path({str(flag)!r}).touch()\nawait asyncio.sleep(7)\nprint('finished')",
    )
    a.wait(a.send("initialize", {"protocolVersion": 1, "clientCapabilities": {}}))
    sid = a.wait(a.send("session/new", {"cwd": str(WORK), "mcpServers": []}))["result"]["sessionId"]
    prompt = a.send("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "begin"}]})
    a.listen(30, until=flag.exists)
    print("cell entered", flag.exists())
    start = time.monotonic()
    print(
        "steer",
        a.wait(
            a.send(
                "_unharnessed/session/steer",
                {"sessionId": sid, "turn": 1, "prompt": [{"type": "text", "text": "text while running"}]},
            )
        ),
        round(time.monotonic() - start, 2),
    )
    print("answer", a.wait(prompt), round(time.monotonic() - start, 2))
    a.close(sid)
    print(
        "updates",
        [
            (e["t"], u.get("sessionUpdate"), u.get("status"))
            for line in (OUT / "steer.out").read_text().splitlines()
            if line.startswith("{")
            and (e := json.loads(line))
            and (u := e["frame"].get("params", {}).get("update", {}))
            and u.get("sessionUpdate") in ("tool_call_update", "agent_message_chunk")
        ],
    )

if which == "runtime":

    def pack(events):
        return [
            (
                e.get("id"),
                e["event"],
                e.get("ename", e.get("status", e.get("text", "")[:100])),
                e.get("cell"),
            )
            for e in events
        ]

    trace = open(OUT / "protocol.out", "w")
    r = Repl(trace)

    def swap():
        global r
        r.close()
        r = Repl(trace)

    def state(op, id="s", **kw):
        req = dict(type=op, id=id, path=str(OUT / "state.dill"), **kw)
        if op == "snapshot":
            req.update(manifest_path=str(OUT / "state.json"))
        r.send(req)
        print(op, r.until_done(id)[-1])

    try:
        if case == "snaps":
            print(r.ready)
            f = str(OUT / "note.txt")
            code = f"""import threading
held=threading.RLock()
held.acquire();held.acquire()
with open({f!r},'w') as notes: notes.write('before')
collection = [notes, held]
alias = _out
def lookup(): return _out
s=42"""
            print(pack(r.execute("init", code)))
            for n in (1, 2):
                state("snapshot")
                swap()
                Path(f).write_text("precious" + str(n))
                state("restore")
                print("bytes", Path(f).read_bytes())
                print(
                    pack(
                        r.execute(
                            "check",
                            "import asyncio\n(held._is_owned(),await asyncio.to_thread(held.acquire,False),notes.closed,collection[0].closed,await asyncio.to_thread(collection[1].acquire,False),alias is _out,lookup() is _out,s)",
                        )
                    )
                )
            swap()
            print(pack(r.execute("tiny", "x=None")))
            state("snapshot", max_variable_bytes=4)
            swap()
            state("restore", max_variable_bytes=4)
            swap()
            print(pack(r.execute("bad", "if True print(42)")))
            print(pack(r.execute("c2", "_out[-1].error[-31:]")))
        if case == "intr":
            text = src.read_text()
            exec(text[text.index("TEAR = ") : text.index('with scenario("frame_atomicity"')])
            for windows in (False, True):
                swap()
                rid = "tear"
                es = r.execute(
                    rid,
                    TEAR.format(windows=windows, rid=rid, write="print('y' * 200000, end='', flush=True)"),
                )
                print(
                    "win",
                    windows,
                    "wire",
                    sum(len(e["text"]) for e in es if e["event"] == "stdout"),
                    "out",
                    result(r.execute("c2", "(len(_out[-1].stdout), _out[-1].status)")),
                )
        if case == "child":
            r.send(dict(type="execute", id="A", code="import time,asyncio\nawait asyncio.sleep(10)"))
            time.sleep(0.2)
            r.send(
                dict(
                    type="execute",
                    id="B",
                    code="async def child():\n    print('start')\n    time.sleep(2)\n    return 42\nawait asyncio.create_task(child())",
                )
            )
            print(pack([r.read(), r.read()]))
            r.send(dict(type="interrupt", id="A"))
            events = []
            while len([e for e in events if e["event"] == "done"]) < 2:
                events.append(r.read(6))
            print("target A", pack(events))
            print(pack(r.execute("c", "(_out[1].status,_out[2].status)")))
        if case == "reuse":
            print(pack(r.execute("same", "print('first')")))
            print(pack(r.execute("same", "print('next')")))
            print(pack(r.execute("lookup", "(_out[1].stdout,_out[2].stdout)")))
            print(
                pack(
                    r.execute(
                        "c4",
                        "import asyncio\nasync def later():\n    await asyncio.sleep(.2)\n    print('from earlier')\ntask=asyncio.create_task(later())",
                    )
                )
            )
            print(pack(r.execute("c4", "await asyncio.sleep(.4)\nprint('actual')")))
            print(pack(r.execute("c6", "(_out[4].stdout,_out[5].stdout)")))
        if case == "state":
            r.send(
                dict(
                    type="execute",
                    id="A",
                    code='import asyncio\nx="half"\nawait asyncio.sleep(1)\nx="finished"',
                )
            )
            time.sleep(0.2)
            state("snapshot")
            print(pack(r.until_done("A")))
            swap()
            state("restore")
            print(pack(r.execute("read", "x")))
    finally:
        r.close()
        trace.close()
```
<!-- AUDIT-PROBE-END -->

</details>

<details>
<summary>Sorties observées des 19 sondes avant correction — cliquer pour déplier</summary>

La vue courte du pilote abrège les très grands textes mais calcule `len` sur le texte complet. `reset=` lit `details.kernelRestarted` ; `None` signifie que la clé n’est pas présente. Les chemins temporaires sont abrégés par `$TMP_AUDIT`. Les mesures complémentaires issues des `.out` sont détaillées dans les fiches.

```text
$ python3 -u "$D/probe.py" target
target rc 0 time 5.69
  toolResult 2 ok reset= False len= 222 ['text'] '[Cell 2 is still running after 1.0 s; it continues in the background (no output yet; _out[2] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=2 stops it.]'
  toolResult 3 ok reset= False len= 240 ['text'] 'B\n[Cell 3 is still running after 1.0 s; it continues in the background (its output so far is above; _out[3] keeps all of it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=3 stops it.]'
  toolResult 5 ok reset= False len= 419 ['text'] 'Cell 2 ignored its interrupt, so the kernel was restarted: variables not saved in its last snapshot are lost.\nis x here False\n\n[Cell 2 ended with an error in the background after 5.0 s]\nKernelRestarted: The cell ignored its interrupt, so the kernel was restarted; variables not saved in its last snapshot are lost.\n\n[Cell 3 ended with an error in the background after 4.0 s]\nB\n\nKernelShutdown: Kernel has been shut down'

$ python3 -u "$D/probe.py" child-cli
child-cli rc 0 time 4.71
  toolResult 2 ok reset= False len= 222 ['text'] '[Cell 2 is still running after 1.0 s; it continues in the background (no output yet; _out[2] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=2 stops it.]'
  toolResult 3 ok reset= False len= 244 ['text'] 'start\n[Cell 3 is still running after 1.0 s; it continues in the background (its output so far is above; _out[3] keeps all of it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=3 stops it.]'
  toolResult 4 ok reset= False len= 723 ['text'] 'Stopped cell 2.\nafter A error\n\n[Cell 2 ended with an error in the background after 2.0 s]\nTraceback (most recent call last):\n  File "<cell-2>", line 3, in <module>\n    await asyncio.sleep(15)\n  File "$TMP_AUDIT/child-cli/home/.local/share/uv/python/cpython-3.11.14-macos-aarch64-none/lib/python3.11/asyncio/tasks.py", line 649, in sleep\n    return await future\n           ^^^^^^^^^^^^\nKeyboardInterrupt\n\n[Cell 3 ended with an error in the background after 1.0 s]\nstart\n\nTraceback (most recent call last):\n  File "<cell-3>", line 5, in <module>\n    await asyncio.create_task(child())\n  File "<cell-3>", line 3, in child\n    time.sleep(2.5)\nKeyboardInterrupt\n'
  toolResult 5 ok reset= False len= 11 ['text'] 'error None\n'

$ python3 -u "$D/probe.py" target-ok
target-ok rc 0 time 4.73
  toolResult 2 ok reset= False len= 222 ['text'] '[Cell 2 is still running after 1.0 s; it continues in the background (no output yet; _out[2] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=2 stops it.]'
  toolResult 3 ok reset= False len= 222 ['text'] '[Cell 3 is still running after 1.0 s; it continues in the background (no output yet; _out[3] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=3 stops it.]'
  toolResult 4 ok reset= False len= 462 ['text'] 'Stopped cell 3.\nafter B\n\n[Cell 3 ended with an error in the background after 1.0 s]\nTraceback (most recent call last):\n  File "<cell-3>", line 1, in <module>\n    await asyncio.sleep(9)\n  File "$TMP_AUDIT/target-ok/home/.local/share/uv/python/cpython-3.11.14-macos-aarch64-none/lib/python3.11/asyncio/tasks.py", line 649, in sleep\n    return await future\n           ^^^^^^^^^^^^\nKeyboardInterrupt\n'
  toolResult 5 ok reset= False len= 67 ['text'] 'states ok error\n\n[Cell 2 ended in the background after 3.5 s]\nA-ok\n'

$ python3 -u "$D/probe.py" busy
busy rc 0 time 2.83
  toolResult 2 ok reset= False len= 222 ['text'] '[Cell 2 is still running after 1.0 s; it continues in the background (no output yet; _out[2] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=2 stops it.]'
  toolResult None ok reset= False len= 164 ['text'] '[The cell is still running after 1.0 s; it continues in the background. Its result comes with a later ipython result, or as a new message once your turn has ended.]'
  toolResult None None reset= None len= 66 ['text'] 'Cell 3 is not running in the background, so this code did not run.'
  toolResult 3 ok reset= False len= 192 ['text'] 'Stopped cell 2.\nlast!\n\n[Cell 2 ended with an error in the background after 2.0 s]\nTraceback (most recent call last):\n  File "<cell-2>", line 2, in <module>\n    time.sleep(8)\nKeyboardInterrupt\n'
  background_cell_completion 4 ok reset= None len= 51 - '[Cell 4 ended in the background after 1.0 s]\nMAYBE\n'

$ python3 -u "$D/probe.py" repr
repr rc 0 time 8.66
  toolResult 2 ok reset= False len= 222 ['text'] '[Cell 2 is still running after 1.0 s; it continues in the background (no output yet; _out[2] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=2 stops it.]'
  toolResult None ok reset= False len= 164 ['text'] '[The cell is still running after 6.0 s; it continues in the background. Its result comes with a later ipython result, or as a new message once your turn has ended.]'
  background_cell_completion 2 ok reset= None len= 49 - '[Cell 2 ended in the background after 8.0 s]\nslow'
  background_cell_completion 3 ok reset= None len= 50 - '[Cell 3 ended in the background after 7.0 s]\nruns\n'

$ python3 -u "$D/probe.py" lost
lost rc 0 time 0.88
  toolResult None error reset= False len= 94 ['text'] '  File "<cell-2>", line 1\n    if True print(42)\n            ^^^^^\nSyntaxError: invalid syntax\n'
  toolResult None error reset= False len= 94 ['text'] '  File "<cell-3>", line 1\n    if True print(43)\n            ^^^^^\nSyntaxError: invalid syntax\n'
  toolResult None None reset= None len= 25 ['text'] 'Kernel has been shut down'
  toolResult 2 ok reset= False len= 11 ['text'] 'new [1, 2]\n'

$ python3 -u "$D/probe.py" budget
budget rc 0 time 4.81
  toolResult 2 ok reset= False len= 30306 ['text'] 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA ... is above; _out[2] keeps all of it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=2 stops it.]'
  toolResult 3 ok reset= False len= 30306 ['text'] 'BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB ... is above; _out[3] keeps all of it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=3 stops it.]'
  toolResult 4 ok reset= False len= 90296 ['text'] 'CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC ... BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB--b\nTAIL_B\n'

$ python3 -u "$D/probe.py" ctx
ctx rc 0 time 1.38
  toolResult 2 ok reset= False len= 30071 ['text'] "'BEGINxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx ... xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n[... result truncated at 1048576 characters ...]"
  toolResult 3 ok reset= False len= 69 ['text'] '1048625 xxxxxxxxxxx\n[... result truncated at 1048576 characters ...]\n'
  toolResult 4 error reset= False len= 30070 ['text'] '[... traceback truncated: kept the newest 1 of 3 entries to fit 1048576 cha ... xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n[... result truncated at 1048576 characters ...]'
  toolResult 5 ok reset= False len= 69 ['text'] '1048713 xxxxxxxxxxx\n[... result truncated at 1048576 characters ...]\n'
  toolResult 6 ok reset= False len= 30071 ['text'] 'firstxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx ... xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxlast\n'
  toolResult 7 ok reset= False len= 129 ['text'] '4194403 \n[... 805,706 characters dropped: the kernel keeps at most 4,194,304 characters of one stream ...]\nxxxxxxxxxxxxxxxxxxxxx\n'
  toolResult 8 ok reset= False len= 30072 ['text'] '[background output (unattributed)]\nBEGINxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx ... xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n[... background output truncated at 65536 chars ...]'
  toolResult 9 ok reset= False len= 2 ['text'] '0\n'
  toolResult None error reset= False len= 95 ['text'] '  File "<cell-10>", line 1\n    if True print(42)\n            ^^^^^\nSyntaxError: invalid syntax\n'
  toolResult 11 ok reset= False len= 135 ['text'] "[(1, 'ok'), (2, 'ok'), (3, 'ok'), (4, 'error'), (5, 'ok'), (6, 'ok'), (7, 'ok'), (8, 'ok'), (9, 'ok'), (10, 'error'), (11, 'running')]\n"
rebind rc 0 time 0.13
  toolResult 2 ok reset= False len= 0 ['text'] ''
  toolResult 3 ok reset= False len= 30068 ['text'] 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx ... xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxok\n'
  toolResult 4 error reset= False len= 171 ['text'] 'Traceback (most recent call last):\n  File "<cell-4>", line 1, in <module>\n    print(_out[-1].stdout[-4:])\n           ~~~~^^^^\nTypeError: \'int\' object is not subscriptable\n'
osc rc 0 time 0.13
  toolResult 2 ok reset= False len= 5 ['text'] 'first'
  toolResult 3 ok reset= False len= 45 ['text'] "'first\\x1b]unfinished\\ncritical last line\\n'\n"

$ python3 -u "$D/probe.py" media
media rc 0 time 5.2
  toolResult 2 ok reset= False len= 0 ['text', 'image'] ''
  toolResult 3 ok reset= False len= 222 ['text'] '[Cell 3 is still running after 1.0 s; it continues in the background (no output yet; _out[3] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=3 stops it.]'
  toolResult 4 ok reset= False len= 44 ['text'] '[Cell 3 ended in the background after 1.7 s]'
  toolResult 5 ok reset= False len= 222 ['text'] '[Cell 5 is still running after 1.0 s; it continues in the background (no output yet; _out[5] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=5 stops it.]'
  background_cell_completion 5 ok reset= None len= 44 - '[Cell 5 ended in the background after 2.0 s]'

$ python3 -u "$D/probe.py" min
min rc 0 time 1.69
  toolResult 2 ok reset= False len= 222 ['text'] '[Cell 2 is still running after 1.0 s; it continues in the background (no output yet; _out[2] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=2 stops it.]'
  toolResult 3 ok reset= False len= 459 ['text'] 'Stopped cell 2.\nfinished\n\n[Cell 2 ended with an error in the background after 1.0 s]\nTraceback (most recent call last):\n  File "<cell-2>", line 2, in <module>\n    await asyncio.sleep(185)\n  File "$TMP_AUDIT/min/home/.local/share/uv/python/cpython-3.11.14-macos-aarch64-none/lib/python3.11/asyncio/tasks.py", line 649, in sleep\n    return await future\n           ^^^^^^^^^^^^\nKeyboardInterrupt\n'

$ python3 -u "$D/probe.py" steer
cell entered True
steer {'jsonrpc': '2.0', 'id': 4, 'result': {}} 0.0
answer {'jsonrpc': '2.0', 'id': 3, 'result': {'stopReason': 'end_turn'}} 7.01
updates [(7.91, 'tool_call_update', 'completed'), (7.93, 'agent_message_chunk', None)]

$ python3 -u "$D/probe.py" cancel
{'jsonrpc': '2.0', 'id': 3, 'result': {'stopReason': 'end_turn'}}
agent ['ok', 'spare']

$ python3 -u "$D/probe.py" normal
normal rc 0 time 60.74
  toolResult 2 ok reset= False len= 221 ['text'] '[Cell 2 is still running after 60 s; it continues in the background (no output yet; _out[2] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=2 stops it.]'
  toolResult 3 ok reset= False len= 469 ['text'] 'Stopped cell 2.\nfinished\n\n[Cell 2 ended with an error in the background after 60 s]\nTraceback (most recent call last):\n  File "<cell-2>", line 2, in <module>\n    await asyncio.sleep(185)\n  File "$TMP_AUDIT/rebuilt/normal/home/.local/share/uv/python/cpython-3.11.14-macos-aarch64-none/lib/python3.11/asyncio/tasks.py", line 649, in sleep\n    return await future\n           ^^^^^^^^^^^^\nKeyboardInterrupt\n'

$ python3 -u "$D/probe.py" max
max rc 0 time 183.68
  toolResult 2 ok reset= False len= 222 ['text'] '[Cell 2 is still running after 180 s; it continues in the background (no output yet; _out[2] will keep it). Its result comes with a later ipython result, or as a new message once your turn has ended. stop_cell=2 stops it.]'
  toolResult 3 ok reset= False len= 466 ['text'] 'Stopped cell 2.\nfinished\n\n[Cell 2 ended with an error in the background after 180 s]\nTraceback (most recent call last):\n  File "<cell-2>", line 2, in <module>\n    await asyncio.sleep(185)\n  File "$TMP_AUDIT/replay/max/home/.local/share/uv/python/cpython-3.11.14-macos-aarch64-none/lib/python3.11/asyncio/tasks.py", line 649, in sleep\n    return await future\n           ^^^^^^^^^^^^\nKeyboardInterrupt\n'

$ python3 -u "$D/probe.py" snaps
{'event': 'ready', 'protocol': 3, 'python': '3.13.9'}
[('init', 'done', 'ok', 1)]
snapshot {'event': 'done', 'id': 's', 'status': 'ok', 'saved': ['alias', 'collection', 'held', 'lookup', 'notes', 's', 'threading'], 'skipped': [], 'pruned': [], 'bytes': 1016, 'background': False}
restore {'event': 'done', 'id': 's', 'status': 'ok', 'restored': ['alias', 'collection', 'held', 'lookup', 'notes', 's', 'threading'], 'failed': []}
bytes b'precious1'
[('check', 'result', '(False, True, True, True, True, True, True, 42)', None), ('check', 'done', 'ok', 2)]
snapshot {'event': 'done', 'id': 's', 'status': 'ok', 'saved': ['alias', 'collection', 'held', 'lookup', 'notes', 's', 'threading'], 'skipped': [], 'pruned': [], 'bytes': 4597, 'background': True}
restore {'event': 'done', 'id': 's', 'status': 'ok', 'restored': ['alias', 'collection', 'held', 'lookup', 'notes', 's', 'threading'], 'failed': []}
bytes b'precious2'
[('check', 'result', '(False, True, True, True, True, True, True, 42)', None), ('check', 'done', 'ok', 3)]
[('tiny', 'done', 'ok', 1)]
snapshot {'event': 'done', 'id': 's', 'status': 'ok', 'saved': ['x'], 'skipped': [], 'pruned': [], 'bytes': 90, 'background': False}
restore {'event': 'done', 'id': 's', 'status': 'error', 'reason': 'load failed: snapshot record exceeds the per-variable byte cap'}
[('bad', 'error', 'SyntaxError', None), ('bad', 'done', 'error', None)]
[('c2', 'result', "'^^\\nSyntaxError: invalid syntax\\n'", None), ('c2', 'done', 'ok', 2)]

$ python3 -u "$D/probe.py" child
[('B', 'stdout', 'start', None), ('B', 'stdout', '\n', None)]
target A [('A', 'error', 'KeyboardInterrupt', None), ('A', 'done', 'error', 1), ('B', 'error', 'KeyboardInterrupt', None), ('B', 'done', 'error', 2)]
[('c', 'result', "('error', 'error')", None), ('c', 'done', 'ok', 3)]

$ python3 -u "$D/probe.py" intr
win False wire 65536 out (0, 'error')
win True wire 65536 out (0, 'error')

$ python3 -u "$D/probe.py" reuse
[('same', 'stdout', 'first', None), ('same', 'stdout', '\n', None), ('same', 'done', 'ok', 1)]
[('same', 'stdout', 'next', None), ('same', 'stdout', '\n', None), ('same', 'done', 'ok', 2)]
[('lookup', 'result', "('first\\n', 'next\\n')", None), ('lookup', 'done', 'ok', 3)]
[('c4', 'done', 'ok', 4)]
[('c4', 'stdout', 'from earlier', None), ('c4', 'stdout', '\n', None), ('c4', 'stdout', 'actual', None), ('c4', 'stdout', '\n', None), ('c4', 'done', 'ok', 5)]
[('c6', 'result', "('', 'from earlier\\nactual\\n')", None), ('c6', 'done', 'ok', 6)]

$ python3 -u "$D/probe.py" state
snapshot {'event': 'done', 'id': 's', 'status': 'ok', 'saved': ['x'], 'skipped': [], 'pruned': [], 'bytes': 105, 'background': False}
[('A', 'done', 'ok', 1)]
restore {'event': 'done', 'id': 's', 'status': 'ok', 'restored': ['x'], 'failed': []}
[('read', 'result', "'half'", None), ('read', 'done', 'ok', 2)]
```

</details>

**Critère de clôture** : aucun arrêt collatéral, aucune perte de namespace attribuée à tort à la cible, aucune tâche acceptée sans moyen de la contrôler ; au moins une preuve de livraison unique par mode, et plus de promesse de récupération ou de budget contredite par les traces. Conserver les cas positifs de restauration et d’interruption. Si certains choix de parité sont délibérément différés, les documenter comme tels.
