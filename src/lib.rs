//! Bibliothèque de McpHub : ce que le binaire et le tableau de bord appellent en Rust.
//!
//! Elle contient la gestion des « agents » (règles, skills et plugins de l'utilisateur
//! branchés dans ses outils), reprise de MemoryPilot, et l'instance courante, dont dépend
//! l'emplacement du dossier des agents. Le moteur partagé se trouve dans
//! `mcphub-core`, les adaptateurs et le routage des appels dans le binaire.

pub mod agents;
pub mod instance;
