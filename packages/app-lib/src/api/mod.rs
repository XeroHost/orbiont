//! API for interacting with Theseus
pub mod bedrock;
pub mod cache;
pub mod curseforge_pack;
pub mod debug_info;
pub mod handler;
pub mod instance;
pub mod invitation;
pub mod jre;
pub mod logs;
pub mod metadata;
pub mod minecraft_auth;
pub mod minecraft_skins;
pub mod onboarding_checklist;
pub mod optifine;
pub mod orbiont;
pub mod pack;
pub mod process;
pub mod server_address;
pub mod settings;
pub mod skin_catalog;
pub mod tags;
pub mod users;
pub mod world_install;
pub mod worlds;

pub mod data {
    pub use crate::state::{
        AppliedContentSetPatch, CacheBehaviour, CacheValueType, ContentFile,
        ContentItem, ContentItemOwner, ContentItemProject, ContentItemVersion,
        CreateInstance, Credentials, Dependency, DirectoryInfo, EditInstance,
        Hooks, InstanceIconBackground, InstanceIconConfig,
        InstanceInstallCandidate, InstanceInstallTarget,
        InstanceLaunchOverridesPatch, InstanceLink, InstanceMetadata,
        InstanceSyncedOption, InstanceSyncedOptions, InstanceTabVisibility,
        JavaVersion, LinkedModpackInfo, MemorySettings, ModLoader,
        OnboardingChecklist, Organization, OwnerType, ProcessMetadata, Project,
        ProjectType, ProjectV3, SearchResult, SearchResults, SearchResultsV3,
        Settings, TeamMember, Theme, User, Version, WindowSize,
    };
    pub use content_management::{
        ContentType, ResolutionPreferences, ResolveContentPlan,
        ResolveContentRequest,
    };
}

pub mod prelude {
    pub use crate::{
        State,
        data::*,
        event::CommandPayload,
        install, instance, jre, metadata, minecraft_auth, onboarding_checklist,
        pack, process, settings,
        state::{ReleaseChannel, db_backup::app_db_backup_dir},
        util::{
            io::{IOError, canonicalize},
            network::{is_network_metered, tcp_listen_any_loopback},
        },
    };
}
