# Banc d'essai McpHub : avec et sans McpHub

- Date : 2026-11-28T21:25:20
- Modèle : claude-sonnet-5-5 (effort medium), SDK 2.14.0
- McpHub : McpHub v5.13.1, démarrage warm
- Délai client par appel d'outil : 60 s
- Tarifs utilisés ($/M tokens) : {'input': 2.0, 'output': 10.0, 'cache_read': 0.1, 'cache_write': 2.5}
- Exécutions : 30

Médianes par tâche et par mode. Coût calculé sur l'usage réel renvoyé par l'API.

| Tâche | Mode | Réussite | Coût médian | Tokens entrée (dont cache lu) | Tokens sortie | Temps médian | Temps p95 | Tours | Appels d'outils | Mémoire max |
|---|---|---|---|---|---|---|---|---|---|---|
| Recherche simple (2 appels) | mcphub | 5/5 | 0.0053 $ | 15,061 (15,051) | 382 | 5.0 s | 6.0 s | 4 | 4 | 264 Mo |
| 20 lectures independantes | mcphub | 5/5 | 0.0062 $ | 16,312 (14,629) | 284 | 3.8 s | 4.0 s | 4 | 3 | 264 Mo |
| Enchainement dependant (4 appels) | mcphub | 5/5 | 0.0081 $ | 24,020 (23,540) | 572 | 5.7 s | 6.1 s | 6 | 6 | 265 Mo |
| Grosse reponse a filtrer (1 500 lignes) | mcphub | 5/5 | 0.0132 $ | 29,855 (29,591) | 451 | 4.9 s | 4.9 s | 4 | 4 | 272 Mo |
| Deux comptes clients, outils homonymes | mcphub | 5/5 | 0.0044 $ | 15,203 (15,193) | 287 | 3.6 s | 4.0 s | 4 | 3 | 262 Mo |
| Appel long (75 s) | mcphub | 5/5 | 0.0107 $ | 28,338 (27,831) | 669 | 117.2 s | 118.2 s | 7 | 6 | 262 Mo |

## Totaux

| Mode | Réussite | Coût total |
|---|---|---|
| mcphub | 30/30 | 0.33 $ |
