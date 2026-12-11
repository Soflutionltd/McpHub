//! Mesures par outil (appels, erreurs, p50 / p95) et écriture différée de `usage-stats.json`.
//!
//! - Les durées sont gardées sur une fenêtre bornée (les 200 derniers appels réels par outil) :
//!   la mémoire ne grandit pas avec l'ancienneté du démon.
//! - Une réponse servie par le cache est comptée à part (`cache_hits`) et n'entre pas dans les
//!   durées : elle ne fausse ni le p50 ni le p95.
//! - `coalesced_reads` counts followers of an in-flight request, not extra server calls or hits.
//! - `cache_usage` regroupe ces compteurs par serveur puis par outil : de quoi choisir, sur
//!   des chiffres, les outils à désigner dans `settings.responseCache.tools`.
//! - `usage-stats.json` n'est plus réécrit à chaque appel : au plus une écriture par
//!   intervalle, atomique, plus une à l'arrêt propre.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::ser::SerializeStruct;

/// Nombre de durées gardées par outil.
pub const LATENCY_WINDOW: usize = 200;
/// Intervalle minimal entre deux écritures de `usage-stats.json`.
pub const USAGE_WRITE_INTERVAL: Duration = Duration::from_secs(2);

/// Mesures d'un outil ("serveur__outil").
#[derive(Debug, Clone, Default)]
pub struct ToolMetrics {
    /// Appels réellement envoyés au serveur (réussis ou non).
    pub calls: u64,
    pub errors: u64,
    /// Réponses servies par le cache, hors `calls` et hors durées.
    pub cache_hits: u64,
    pub coalesced_reads: u64,
    latencies_ms: VecDeque<u64>,
}

impl ToolMetrics {
    pub fn record_call(&mut self, elapsed_ms: u64, is_error: bool) {
        self.calls += 1;
        if is_error {
            self.errors += 1;
        }
        if self.latencies_ms.len() == LATENCY_WINDOW {
            self.latencies_ms.pop_front();
        }
        self.latencies_ms.push_back(elapsed_ms);
    }

    pub fn record_cache_hit(&mut self) {
        self.cache_hits += 1;
    }

    /// Centile par rang le plus proche sur la fenêtre ; `None` sans aucun appel réel.
    pub fn percentile_ms(&self, percent: u32) -> Option<u64> {
        if self.latencies_ms.is_empty() {
            return None;
        }
        let mut sorted: Vec<u64> = self.latencies_ms.iter().copied().collect();
        sorted.sort_unstable();
        let rank = (sorted.len() * percent as usize).div_ceil(100).max(1);
        sorted.get(rank - 1).copied()
    }
}

impl serde::Serialize for ToolMetrics {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let fields = 6 + usize::from(self.coalesced_reads != 0);
        let mut state = serializer.serialize_struct("ToolMetrics", fields)?;
        state.serialize_field("calls", &self.calls)?;
        state.serialize_field("errors", &self.errors)?;
        state.serialize_field("cache_hits", &self.cache_hits)?;
        if self.coalesced_reads != 0 {
            state.serialize_field("coalesced_reads", &self.coalesced_reads)?;
        }
        state.serialize_field("p50_ms", &self.percentile_ms(50))?;
        state.serialize_field("p95_ms", &self.percentile_ms(95))?;
        state.serialize_field("samples", &self.latencies_ms.len())?;
        state.end()
    }
}

/// Réponses servies par le cache et appels envoyés au serveur.
#[derive(Debug, Default, Clone, Copy, PartialEq, serde::Serialize)]
pub struct CacheCounts {
    pub served_from_cache: u64,
    pub sent_to_server: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub coalesced_reads: u64,
}

fn is_zero(count: &u64) -> bool {
    *count == 0
}

impl CacheCounts {
    fn add(&mut self, tool: &ToolMetrics) {
        self.served_from_cache += tool.cache_hits;
        self.sent_to_server += tool.calls;
        self.coalesced_reads += tool.coalesced_reads;
    }
}

#[derive(Debug, Default, serde::Serialize)]
pub struct ServerCacheUsage {
    #[serde(flatten)]
    pub total: CacheCounts,
    pub tools: BTreeMap<String, CacheCounts>,
}

/// Usage du cache depuis le démarrage du démon, par serveur puis par outil.
#[derive(Debug, Default, serde::Serialize)]
pub struct CacheUsage {
    #[serde(flatten)]
    pub total: CacheCounts,
    pub servers: BTreeMap<String, ServerCacheUsage>,
}

/// `tools` : mesures par "serveur__outil" ; `servers` : les serveurs connus, pour couper la clé
/// au bon endroit quand un nom de serveur contient lui-même "__" (le plus long l'emporte).
pub fn cache_usage<'a>(
    tools: &HashMap<String, ToolMetrics>,
    servers: impl Iterator<Item = &'a String> + Clone,
) -> CacheUsage {
    let mut usage = CacheUsage::default();
    for (key, metrics) in tools {
        let known = servers
            .clone()
            .filter_map(|server| {
                let tool = key.strip_prefix(server.as_str())?.strip_prefix("__")?;
                Some((server.as_str(), tool))
            })
            .max_by_key(|(server, _)| server.len());
        let Some((server, tool)) = known.or_else(|| key.split_once("__")) else {
            continue;
        };
        usage.total.add(metrics);
        let entry = usage.servers.entry(server.to_string()).or_default();
        entry.total.add(metrics);
        entry
            .tools
            .entry(tool.to_string())
            .or_default()
            .add(metrics);
    }
    usage
}

#[derive(Default)]
struct UsageState {
    pending: Option<HashMap<String, u64>>,
    flush_scheduled: bool,
    writes: u64,
}

/// Écriture différée des compteurs d'usage : N appels rapprochés ne donnent qu'une écriture.
pub struct UsageWriter {
    path: PathBuf,
    interval: Duration,
    state: Mutex<UsageState>,
}

impl UsageWriter {
    pub fn new(path: PathBuf, interval: Duration) -> Self {
        Self {
            path,
            interval,
            state: Mutex::new(UsageState::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, UsageState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The first success of a burst snapshots all routing counters. While
    /// pending, only the counter just changed needs replacing. Callers hold
    /// the metrics lock so two updates cannot arrive in reverse order.
    pub fn schedule(self: &Arc<Self>, snapshot: &HashMap<String, u64>, changed: &str) {
        {
            let mut state = self.state();
            if let Some(pending) = state.pending.as_mut() {
                let count = snapshot[changed];
                if let Some(previous) = pending.get_mut(changed) {
                    *previous = count;
                } else {
                    pending.insert(changed.to_string(), count);
                }
            } else {
                state.pending = Some(snapshot.clone());
            }
            if state.flush_scheduled {
                return;
            }
            state.flush_scheduled = true;
        }
        let writer = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(writer.interval).await;
            writer.state().flush_scheduled = false;
            let flushed = tokio::task::spawn_blocking(move || writer.flush()).await;
            if let Err(e) = flushed {
                eprintln!(
                    "[McpHub][WARN] usage-stats.json : ecriture interrompue : {}",
                    e
                );
            }
        });
    }

    /// Écrit tout de suite ce qui attend (arrêt propre). Sans rien en attente : aucune écriture.
    pub fn flush(&self) {
        let Some(snapshot) = self.state().pending.take() else {
            return;
        };
        let written = serde_json::to_value(&snapshot)
            .map_err(|e| e.to_string())
            .and_then(|json| crate::config::write_raw_atomic(&self.path, &json));
        match written {
            Ok(()) => self.state().writes += 1,
            Err(e) => {
                eprintln!("[McpHub][WARN] usage-stats.json non ecrit : {}", e);
                // Rien n'est perdu : la prochaine écriture reprend cet état, sauf plus récent.
                self.state().pending.get_or_insert(snapshot);
            }
        }
    }

    #[cfg(test)]
    fn writes(&self) -> u64 {
        self.state().writes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centiles_sur_une_serie_connue() {
        let mut m = ToolMetrics::default();
        assert_eq!(m.percentile_ms(50), None);
        // 1..=100 dans le desordre : p50 = 50, p95 = 95 (rang le plus proche).
        for v in (1..=100u64).rev() {
            m.record_call(v, false);
        }
        assert_eq!(m.percentile_ms(50), Some(50));
        assert_eq!(m.percentile_ms(95), Some(95));
        assert_eq!(m.percentile_ms(100), Some(100));

        let mut m = ToolMetrics::default();
        for v in [10, 20, 30, 40, 1000] {
            m.record_call(v, false);
        }
        assert_eq!(m.percentile_ms(50), Some(30));
        assert_eq!(m.percentile_ms(95), Some(1000));

        let mut m = ToolMetrics::default();
        m.record_call(7, true);
        assert_eq!(
            (m.percentile_ms(50), m.percentile_ms(95)),
            (Some(7), Some(7))
        );
    }

    #[test]
    fn fenetre_bornee_aux_200_dernieres_durees() {
        let mut m = ToolMetrics::default();
        for _ in 0..300 {
            m.record_call(5000, false);
        }
        for _ in 0..LATENCY_WINDOW {
            m.record_call(10, false);
        }
        assert_eq!(m.calls, 500);
        assert_eq!(m.latencies_ms.len(), LATENCY_WINDOW);
        assert_eq!(
            m.percentile_ms(95),
            Some(10),
            "les anciennes durees sont sorties de la fenetre"
        );
    }

    #[test]
    fn un_hit_de_cache_ne_fausse_pas_les_durees() {
        let mut m = ToolMetrics::default();
        m.record_call(100, false);
        m.record_call(300, true);
        for _ in 0..50 {
            m.record_cache_hit();
        }
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "calls": 2, "errors": 1, "cache_hits": 50,
                "p50_ms": 100, "p95_ms": 300, "samples": 2
            })
        );
        let only_hits = {
            let mut m = ToolMetrics::default();
            m.record_cache_hit();
            serde_json::to_value(&m).unwrap()
        };
        assert_eq!(only_hits["p50_ms"], serde_json::Value::Null);
    }

    #[test]
    fn usage_du_cache_par_serveur_et_par_outil() {
        let tool = |calls: u64, hits: u64| {
            let mut m = ToolMetrics::default();
            for _ in 0..calls {
                m.record_call(10, false);
            }
            for _ in 0..hits {
                m.record_cache_hit();
            }
            m
        };
        let tools = HashMap::from([
            ("docs__resolve-id".to_string(), tool(2, 8)),
            ("docs__query-docs".to_string(), tool(5, 0)),
            ("my__srv__list_x".to_string(), tool(1, 3)),
            ("my__get_y".to_string(), tool(4, 0)),
        ]);
        let servers = ["docs", "my", "my__srv"].map(String::from);
        let usage = serde_json::to_value(cache_usage(&tools, servers.iter())).unwrap();
        assert_eq!(
            usage,
            serde_json::json!({
                "served_from_cache": 11, "sent_to_server": 12,
                "servers": {
                    "docs": {
                        "served_from_cache": 8, "sent_to_server": 7,
                        "tools": {
                            "query-docs": {"served_from_cache": 0, "sent_to_server": 5},
                            "resolve-id": {"served_from_cache": 8, "sent_to_server": 2}
                        }
                    },
                    "my": {
                        "served_from_cache": 0, "sent_to_server": 4,
                        "tools": {"get_y": {"served_from_cache": 0, "sent_to_server": 4}}
                    },
                    "my__srv": {
                        "served_from_cache": 3, "sent_to_server": 1,
                        "tools": {"list_x": {"served_from_cache": 3, "sent_to_server": 1}}
                    }
                }
            })
        );
        // Serveur inconnu : la cle est coupee au premier separateur.
        let unknown = cache_usage(&tools, [].iter());
        assert_eq!(
            unknown.servers["my"].tools["srv__list_x"].served_from_cache,
            3
        );
    }

    fn temp_stats(name: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("mcphub-usage-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage-stats.json");
        (dir, path)
    }

    fn read_stats(path: &PathBuf) -> HashMap<String, u64> {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn une_seule_ecriture_pour_des_appels_rapproches() {
        let (dir, path) = temp_stats("burst");
        let writer = Arc::new(UsageWriter::new(path.clone(), Duration::from_millis(150)));
        for n in 1..=20u64 {
            writer.schedule(&HashMap::from([("s__get_x".to_string(), n)]), "s__get_x");
        }
        assert_eq!(writer.writes(), 0, "rien n'est ecrit pendant la rafale");
        assert!(!path.exists());
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(writer.writes(), 1);
        assert_eq!(
            read_stats(&path)["s__get_x"],
            20,
            "le dernier etat est celui ecrit"
        );
        // Ecriture atomique : aucun fichier temporaire ne reste a cote.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // Une nouvelle rafale apres l'intervalle donne une nouvelle ecriture, pas plus.
        writer.schedule(&HashMap::from([("s__get_x".to_string(), 21)]), "s__get_x");
        writer.schedule(&HashMap::from([("s__get_x".to_string(), 22)]), "s__get_x");
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(writer.writes(), 2);
        assert_eq!(read_stats(&path)["s__get_x"], 22);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn burst_keeps_prior_counts_and_new_keys() {
        let (dir, path) = temp_stats("many-tools");
        let writer = Arc::new(UsageWriter::new(path.clone(), Duration::from_secs(3600)));
        let mut counts = HashMap::from([("s__a".into(), 12), ("s__b".into(), 1)]);
        writer.schedule(&counts, "s__b");
        counts.insert("s__c".into(), 1);
        writer.schedule(&counts, "s__c");
        counts.insert("s__a".into(), 13);
        writer.schedule(&counts, "s__a");
        writer.flush();
        assert_eq!(read_stats(&path), counts);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn flush_a_l_arret_ecrit_ce_qui_attend() {
        let (dir, path) = temp_stats("flush");
        let writer = Arc::new(UsageWriter::new(path.clone(), Duration::from_secs(3600)));
        writer.flush();
        assert_eq!(writer.writes(), 0, "rien en attente : rien d'ecrit");
        assert!(!path.exists());
        writer.schedule(&HashMap::from([("s__get_x".to_string(), 3)]), "s__get_x");
        assert!(!path.exists(), "l'ecriture differee n'a pas encore eu lieu");
        writer.flush();
        assert_eq!(writer.writes(), 1);
        assert_eq!(read_stats(&path)["s__get_x"], 3);
        writer.flush();
        assert_eq!(
            writer.writes(),
            1,
            "un second flush sans nouveaute n'ecrit pas"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
