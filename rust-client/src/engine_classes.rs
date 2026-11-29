//! Rust implementation of the immutable class-parent lookup and static 0.745
//! class/creatable/service catalogs used by native engine bindings and host code.
//! This module deliberately does not interact with Luau.

use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::slice;
use std::str;
use std::sync::{Arc, Mutex, OnceLock, Weak};

// The snapshot schema is bounded elsewhere, but the FFI boundary enforces its
// own limits because it may be called independently of snapshot parsing.
const MAX_CLASS_GRAPH_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLASS_COUNT: usize = 100_000;
const MAX_CLASS_NAME_BYTES: usize = 1024;
const MAX_CACHED_CLOSURE_BYTES: usize = 2 * 1024 * 1024;
const MAX_RAW_JSON_CACHE_BYTES: usize = 64 * 1024;
const MAX_PINNED_RAW_JSON_VARIANTS: usize = 4;
// Conservative allowance for hash-table buckets/control bytes, per-string
// allocator overhead, and each closure's map entry. This intentionally
// overestimates the retained representation instead of counting string bytes
// alone.
const CACHE_ENTRY_OVERHEAD_BYTES: usize = 256;
const CACHE_NAME_OVERHEAD_BYTES: usize = 128;
const MAX_SHARED_CLASS_GRAPHS: usize = 16;

const PINNED_CLASS_PARENTS_JSON: &str = include_str!("../../runtime/class-parents-745.json");
const NO_PARENT: u16 = u16::MAX;

/// Sorted static slice of all 342 creatable classes in `runtime/class-constructors-745.json`.
const CREATABLE_CLASSES: &[&str] = &[
    "Accessory", "AccessoryDescription", "Accoutrement", "Actor", "AdGui", "AdPlacement",
    "AdPortal", "AdvancedDragger", "AirController", "AlignOrientation", "AlignPosition", "AngularVelocity",
    "Animation", "AnimationConstraint", "AnimationController", "AnimationGraphDefinition", "AnimationNodeDefinition", "AnimationRigData",
    "AnimationValueNodeDefinition", "AnimationValueOutputDefinition", "Animator", "Annotation", "ArcHandles", "Atmosphere",
    "AtmosphereSensor", "Attachment", "AudioAnalyzer", "AudioChannelMixer", "AudioChannelSplitter", "AudioChorus",
    "AudioCompressor", "AudioDeviceInput", "AudioDeviceOutput", "AudioDistortion", "AudioEcho", "AudioEmitter",
    "AudioEqualizer", "AudioFader", "AudioFilter", "AudioFlanger", "AudioGate", "AudioLimiter",
    "AudioListener", "AudioPitchShifter", "AudioPlayer", "AudioRecorder", "AudioReverb", "AudioSearchParams",
    "AudioSpeechToText", "AudioTextToSpeech", "AudioTremolo", "AudioWindSynthesizer", "AvatarAccessoryRules", "AvatarAnimationRules",
    "AvatarBodyRules", "AvatarClothingRules", "AvatarCollisionRules", "AvatarRules", "Backpack", "BallSocketConstraint",
    "Beam", "BillboardGui", "BinaryStringValue", "BindableEvent", "BindableFunction", "BlockMesh",
    "BloomEffect", "BlurEffect", "BodyAngularVelocity", "BodyColors", "BodyForce", "BodyGyro",
    "BodyPartDescription", "BodyPosition", "BodyThrust", "BodyVelocity", "Bone", "BoolValue",
    "BoxHandleAdornment", "BrickColorValue", "BubbleChatMessageProperties", "BuoyancySensor", "CFrameValue", "Camera",
    "CanvasGroup", "CharacterMesh", "ChorusSoundEffect", "ClickDetector", "ClimbController", "Clouds",
    "Color3Value", "ColorCorrectionEffect", "ColorGradingEffect", "CompositeValueCurve", "CompressorSoundEffect", "ConeHandleAdornment",
    "Configuration", "ControlState", "ControllerManager", "ControllerPartSensor", "CornerWedgePart", "CurveAnimation",
    "CustomEvent", "CustomEventReceiver", "CylinderHandleAdornment", "CylinderMesh", "CylindricalConstraint", "DataStoreGetOptions",
    "DataStoreIncrementOptions", "DataStoreOptions", "DataStoreSetOptions", "Decal", "DepthOfFieldEffect", "Dialog",
    "DialogChoice", "DigitsRigDescription", "DistortionSoundEffect", "DoubleConstrainedValue", "DragDetector", "Dragger",
    "EchoSoundEffect", "EqualizerSoundEffect", "EulerRotationCurve", "ExperienceInviteOptions", "Explosion", "FaceControls",
    "FeatureMatchingTable", "FileMesh", "Fire", "Flag", "FlagStand", "FlangeSoundEffect",
    "FloatCurve", "FloorWire", "FluidForceSensor", "Folder", "ForceField", "Frame",
    "FunctionalTest", "GeneratedFolder", "GetTextBoundsParams", "Glue", "GroundController", "GuiMain",
    "Handles", "HapticEffect", "Hat", "HiddenSurfaceRemovalAsset", "Highlight", "HingeConstraint",
    "Hint", "Hole", "HopperBin", "Humanoid", "HumanoidController", "HumanoidDescription",
    "HumanoidRigDescription", "IKControl", "ImageButton", "ImageHandleAdornment", "ImageLabel", "InputAction",
    "InputActionLabel", "InputBinding", "InputContext", "IntConstrainedValue", "IntValue", "IntersectOperation",
    "Keyframe", "KeyframeMarker", "KeyframeSequence", "LineForce", "LineHandleAdornment", "LinearVelocity",
    "LocalScript", "LocalizationTable", "MakeupDescription", "ManualGlue", "ManualWeld", "MarkerCurve",
    "MaterialVariant", "MeshPart", "Message", "Model", "ModuleScript", "Motor",
    "Motor6D", "MotorFeature", "NegateOperation", "NoCollisionConstraint", "NumberPose", "NumberValue",
    "ObjectValue", "OperationGraph", "Pants", "Part", "PartOperation", "PartOperationAsset",
    "ParticleEmitter", "ParticleEmitter2D", "Path2D", "Path3D", "PathfindingLink", "PathfindingModifier",
    "PitchShiftSoundEffect", "Plane", "PlaneConstraint", "PointLight", "Pose", "PrismaticConstraint",
    "ProceduralModel", "ProximityPrompt", "PyramidHandleAdornment", "RayValue", "ReflectionMetadata", "ReflectionMetadataCallbacks",
    "ReflectionMetadataClass", "ReflectionMetadataClasses", "ReflectionMetadataEnum", "ReflectionMetadataEnumItem", "ReflectionMetadataEnums", "ReflectionMetadataEvents",
    "ReflectionMetadataFunctions", "ReflectionMetadataMember", "ReflectionMetadataProperties", "ReflectionMetadataYieldFunctions", "RemoteEvent", "RemoteFunction",
    "RenderingTest", "ReverbSoundEffect", "RigidConstraint", "RocketPropulsion", "RodConstraint", "RopeConstraint",
    "Rotate", "RotateP", "RotateV", "RotationCurve", "ScreenGui", "Script",
    "ScrollingFrame", "Seat", "SelectionBox", "SelectionPartLasso", "SelectionPointLasso", "SelectionSphere",
    "Shirt", "ShirtGraphic", "SkateboardController", "SkateboardPlatform", "Skin", "Sky",
    "Smoke", "Snap", "Sound", "SoundGroup", "Sparkles", "SpawnLocation",
    "SpecialMesh", "SphereHandleAdornment", "SpotLight", "SpringConstraint", "StarterGear", "StateMachineTransitionDefinition",
    "StringValue", "StyleDerive", "StyleLink", "StyleQuery", "StyleRule", "StyleSheet",
    "SunRaysEffect", "SurfaceAppearance", "SurfaceGui", "SurfaceLight", "SurfaceSelection", "SwimController",
    "Team", "TeleportOptions", "TerrainDetail", "TerrainRegion", "TextBox", "TextButton",
    "TextChannel", "TextChannelWindow", "TextChatCommand", "TextChatMessageProperties", "TextDocument", "TextGenerator",
    "TextLabel", "Texture", "Tool", "Torque", "TorsionSpringConstraint", "Trail",
    "TremoloSoundEffect", "TrussPart", "Tween", "UIAspectRatioConstraint", "UIBlur", "UICorner",
    "UIDragDetector", "UIFlexItem", "UIGradient", "UIGridLayout", "UIListLayout", "UIPadding",
    "UIPageLayout", "UIScale", "UIShadow", "UISizeConstraint", "UIStroke", "UITableLayout",
    "UITextSizeConstraint", "UnionOperation", "UniversalConstraint", "UnreliableRemoteEvent", "ValueCurve", "Vector2Value",
    "Vector3Curve", "Vector3Value", "VectorForce", "VehicleController", "VehicleSeat", "VelocityMotor",
    "VideoDisplay", "VideoFrame", "VideoPlayer", "ViewportCamera", "ViewportFrame", "VisualizationMode",
    "VisualizationModeCategory", "WedgePart", "Weld", "WeldConstraint", "Wire", "WireframeHandleAdornment",
    "WorkspaceAnnotation", "WorldModel", "WrapDeformer", "WrapLayer", "WrapTarget", "WrapTextureTransfer",
];

/// Sorted static slice of the 32 client-owned local services supported by the local host.
const LOCAL_SERVICE_CLASSES: &[&str] = &[
    "AnimationClipProvider", "CollectionService", "ContentProvider", "ContextActionService", "CoreGui", "CorePackages",
    "Debris", "EncodingService", "GuiService", "HttpService", "JointsService", "KeyframeSequenceProvider",
    "Lighting", "LocalizationService", "MaterialService", "PathfindingService", "PhysicsService", "ReplicatedFirst",
    "RunService", "ServerScriptService", "ServerStorage", "SharedTableRegistry", "SoundService", "Stats",
    "Teams", "TestService", "TextService", "TweenService", "UserInputService", "VRService",
    "VirtualInputManager", "VirtualUser",
];

/// Sorted static slice of all 344 `Service`-tagged classes in Roblox 0.745 `API-Dump.json`.
const SERVICE_CLASSES: &[&str] = &[
    "AccountService", "AchievementService", "ActivityHistoryEventService", "AdService", "AnalyticsService", "AnimatedImageService",
    "AnimationClipProvider", "AnimationFromVideoCreatorService", "AnimationFromVideoCreatorStudioService", "AnnotationsService", "AppAgeSignalsService", "AppLifecycleObserverService",
    "AppRatingPromptService", "AppStorageService", "AppUpdateService", "AssetCounterService", "AssetDeliveryProxy", "AssetImportService",
    "AssetManagerService", "AssetQualityService", "AssetService", "AudioFocusService", "AvatarChatService", "AvatarCreationService",
    "AvatarEditorService", "AvatarImportService", "AvatarSettings", "BackendReplicatedStorage", "BackendServerScriptService", "BackendServerStorage",
    "BadgeService", "BranchService", "BrowserService", "BugReporterService", "CSGDictionaryService", "CacheableContentProvider",
    "CallingService", "CalloutService", "CaptureService", "ChangeHistoryService", "ChangeHistoryStreamingService", "Chat",
    "ClientStorageService", "CloudCRUDService", "CloudClientService", "CloudExecutionService", "ClusterPacketCache", "CollaboratorsService",
    "CollectionService", "CommerceService", "ConfigService", "ConfigureServerService", "ConnectivityService", "ContentProvider",
    "ContextActionService", "ControllerService", "CookiesService", "CoreGui", "CoreGuiConfiguration", "CorePackages",
    "CoreScriptDebuggingManagerHelper", "CoreScriptSyncService", "CreationDBService", "CreatorStoreService", "CrossDMScriptChangeListener", "DataStoreService",
    "Debris", "DebugSettings", "DebuggablePluginWatcher", "DebuggerConnectionManager", "DebuggerManager", "DebuggerUIService",
    "DeferredAssetManagerService", "DesignFoundationsService", "DeviceDisplayService", "DeviceIdService", "DraftsService", "DraggerService",
    "EditableService", "EditorSourceService", "EncodingService", "EventIngestService", "ExampleV2Service", "ExperienceAuthService",
    "ExperienceNotificationService", "ExperienceService", "ExperienceStateCaptureService", "ExperienceStateRecordingService", "ExplorerServiceVisibilityService", "ExternalIdentityService",
    "FaceAnimatorService", "FacialAgeEstimationService", "FacialAnimationRecordingService", "FacialAnimationStreamingServiceV2", "FeatureMatchingService", "FeatureRestrictionManager",
    "FileManagerService", "FileSyncReplicationService", "FlagStandService", "FlyweightService", "FriendService", "FriendsCallingService",
    "GamePassService", "GameSettings", "GamepadService", "GenerationService", "GenericChallengeService", "Geometry",
    "GeometryService", "GongService", "GroupService", "GuiService", "GuidRegistryService", "HSRDataContentProvider",
    "HapticService", "HarmonyService", "HeapProfilerService", "HeatmapQueryService", "HeatmapService", "HeightmapImporterService",
    "HiddenPlayerService", "Hopper", "HttpRbxApiService", "HttpService", "ILegacyStudioBridge", "IXPService",
    "ImageScreenCaptureService", "IncrementalPatchBuilder", "InputReplayService", "InsertService", "InstanceExtensionsService", "InstanceFileSyncService",
    "InstanceRegistryService", "IntegrityService", "IntentService", "InternalMessagingService", "InternalMessagingServiceVerifier", "JointsService",
    "KeyboardService", "KeyframeSequenceProvider", "LanguageService", "LegacyStudioBridge", "Lighting", "LinkingService",
    "LiveScriptingService", "LiveSyncService", "LocalStorageService", "LocalizationService", "LodDataService", "LogReporterService",
    "LogService", "LoginService", "LuaSettings", "LuaWebService", "LuauExpressionService", "LuauScriptAnalyzerService",
    "MLModelDeliveryService", "MLService", "MarketplaceService", "MatchmakingService", "MaterialGenerationService", "MaterialService",
    "MemStorageService", "MemoryStoreService", "MeshContentProvider", "MessageBusService", "MessagingService", "MetaBreakpointManager",
    "MicroProfilerService", "ModerationService", "MomentsService", "MouseService", "NetworkClient", "NetworkServer",
    "NetworkSettings", "NonReplicatedCSGDictionaryService", "NotificationService", "OmniRecommendationsService", "OpenCloudService", "PackageService",
    "PackageUIService", "Packages", "PartyEmulatorService", "PatchBundlerFileWatch", "PathfindingService", "PerformanceControlService",
    "PermissionsService", "PhysicsService", "PhysicsSettings", "PinShortcutService", "PlaceAssetIdsService", "PlaceStatsService",
    "PlacesService", "PlatformCloudStorageService", "PlatformFriendsService", "PlatformLibraries", "PlayerDataService", "PlayerEmulatorService",
    "PlayerHydrationService", "PlayerViewService", "Players", "PluginConnectionService", "PluginDebugService", "PluginGuiService",
    "PluginManagementService", "PluginPolicyService", "PointsService", "PolicyService", "PopLatencyService", "Preloaded",
    "ProceduralBehaviorSchedulerService", "ProcessInstancePhysicsService", "ProjectService", "ProximityPromptService", "PublishService", "QueueService",
    "RbxAnalyticsService", "RecommendationService", "ReflectionService", "RemoteCommandService", "RemoteCursorService", "RemoteDebuggerServer",
    "RenderSettings", "ReplicatedFirst", "ReplicatedStorage", "RequestOrchestratorService", "RibbonNotificationService", "RobloxPluginGuiService",
    "RobloxReplicatedStorage", "RobloxServerStorage", "RolloutValidationService", "RomarkRbxAnalyticsService", "RomarkService", "RtMessagingService",
    "RunService", "RuntimeContentService", "RuntimeScriptService", "SafetyService", "SceneAnalysisService", "ScriptChangeService",
    "ScriptCloneWatcher", "ScriptCloneWatcherHelper", "ScriptCommitService", "ScriptContext", "ScriptDebuggerService", "ScriptEditorService",
    "ScriptProfilerService", "ScriptRegistrationService", "ScriptScannerService", "ScriptService", "Selection", "SelectionHighlightManager",
    "SerializationService", "ServerScriptService", "ServerStorage", "ServiceVisibilityService", "SessionCheckService", "SessionService",
    "SharedTableRegistry", "SlimAnimationReplicationService", "SlimContentProvider", "SlimDebugSettings", "SlimReplicationService", "SlimService",
    "SmoothVoxelsUpgraderService", "SocialService", "SolidModelContentProvider", "SoundService", "SoundShimService", "SpawnerService",
    "StartPageService", "StarterGui", "StarterPack", "StarterPlayer", "StartupMessageService", "Stats",
    "StopWatchReporter", "Studio", "StudioAssetService", "StudioCameraService", "StudioCaptureService", "StudioData",
    "StudioDeviceEmulatorService", "StudioDeviceSimulatorService", "StudioPublishService", "StudioScriptDebugEventListener", "StudioSdkService", "StudioService",
    "StudioTestService", "StudioUserService", "StudioWidgetsService", "StylingService", "SystemThemeService", "TaskScheduler",
    "TeamCreateData", "TeamCreatePublishService", "TeamCreateService", "Teams", "TelemetryService", "TeleportService",
    "TemporaryCageMeshProvider", "TemporaryScriptService", "TestCoordinatorService", "TestService", "TextBoxService", "TextChatService",
    "TextService", "TextureGenerationService", "ThirdPartyUserService", "TimerService", "ToastNotificationService", "TouchInputService",
    "TraceRouteService", "TracerService", "TutorialService", "TweenService", "UGCAvatarService", "UGCValidationService",
    "UIDragDetectorService", "UniqueIdLookupService", "UnvalidatedAssetService", "UserGameSettings", "UserInputService", "UserService",
    "UserStorageService", "VRService", "VRStatusService", "VersionControlService", "VideoCaptureService", "VideoScreenCaptureService",
    "VideoService", "VirtualInputManager", "VirtualUser", "VisibilityCheckDispatcher", "Visit", "VisualizationModeService",
    "VoiceChatInternal", "VoiceChatService", "WebSocketService", "WebViewService", "WindowProtocolService", "Workspace",
    "WrapContentProvider", "WrapDeformMeshProvider",
];

#[derive(Deserialize)]
#[serde(untagged)]
enum BorrowedParent<'a> {
    #[serde(borrow)]
    Name(&'a str),
    Other(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
struct BorrowedClassParentsFile<'a> {
    #[serde(borrow)]
    parents: HashMap<&'a str, BorrowedParent<'a>>,
}

struct StaticClassTable {
    sorted_classes: Box<[&'static str]>,
    id_by_name: HashMap<&'static str, u16>,
    parent_index: Box<[u16]>,
    in_raw_745_graph: Box<[bool]>,
    ancestry_chains: Box<[Box<[&'static str]>]>,
}

impl StaticClassTable {
    fn build() -> Self {
        let parsed: BorrowedClassParentsFile<'static> =
            serde_json::from_str(PINNED_CLASS_PARENTS_JSON)
                .expect("pinned runtime/class-parents-745.json must parse");

        let mut raw_edges: HashMap<&'static str, &'static str> =
            HashMap::with_capacity(parsed.parents.len());
        let mut all_names: HashSet<&'static str> =
            HashSet::with_capacity(parsed.parents.len() + 16);

        for (class, parent) in parsed.parents {
            all_names.insert(class);
            if let BorrowedParent::Name(parent_name) = parent {
                all_names.insert(parent_name);
                raw_edges.insert(class, parent_name);
            }
        }

        let mut extended_edges = raw_edges.clone();
        for (extra_class, extra_parent) in [
            ("GlobalSettings", "GenericSettings"),
            ("GenericSettings", "ServiceProvider"),
            ("ServiceProvider", "Instance"),
            ("PluginManager", "Instance"),
        ] {
            all_names.insert(extra_class);
            all_names.insert(extra_parent);
            extended_edges.entry(extra_class).or_insert(extra_parent);
        }

        let mut sorted: Vec<&'static str> = all_names.into_iter().collect();
        sorted.sort_unstable();
        assert!(sorted.len() < NO_PARENT as usize);

        let mut id_by_name = HashMap::with_capacity(sorted.len());
        for (idx, &name) in sorted.iter().enumerate() {
            id_by_name.insert(name, idx as u16);
        }
        id_by_name.shrink_to_fit();

        let mut parent_index = vec![NO_PARENT; sorted.len()];
        let mut in_raw_745_graph = vec![false; sorted.len()];
        for (idx, &name) in sorted.iter().enumerate() {
            if raw_edges.contains_key(name) {
                in_raw_745_graph[idx] = true;
            }
            if let Some(&parent_name) = extended_edges.get(name) {
                parent_index[idx] = id_by_name[parent_name];
            }
        }

        let mut ancestry_chains = Vec::with_capacity(sorted.len());
        for (idx, &name) in sorted.iter().enumerate() {
            let mut chain = Vec::with_capacity(8);
            let mut cur = idx as u16;
            let mut hops = 0usize;
            while cur != NO_PARENT && hops <= sorted.len() {
                chain.push(sorted[cur as usize]);
                cur = parent_index[cur as usize];
                hops += 1;
            }
            if chain.is_empty() {
                chain.push(name);
            }
            ancestry_chains.push(chain.into_boxed_slice());
        }

        Self {
            sorted_classes: sorted.into_boxed_slice(),
            id_by_name,
            parent_index: parent_index.into_boxed_slice(),
            in_raw_745_graph: in_raw_745_graph.into_boxed_slice(),
            ancestry_chains: ancestry_chains.into_boxed_slice(),
        }
    }

    /// Exact zero-alloc `O(1)` equivalent of `AncestryIndex::is_a` for the pinned
    /// `runtime/class-parents-745.json` graph.
    #[inline]
    fn raw_745_is_a(&self, actual: &str, requested: &str) -> bool {
        if actual == requested || requested == "Instance" || requested == "Object" {
            return true;
        }
        let Some(&actual_id) = self.id_by_name.get(actual) else {
            return false;
        };
        if !self.in_raw_745_graph[actual_id as usize] {
            return false;
        }
        let Some(&requested_id) = self.id_by_name.get(requested) else {
            return false;
        };
        let mut cur = self.parent_index[actual_id as usize];
        while cur != NO_PARENT {
            if cur == requested_id {
                return true;
            }
            // In `class-parents-745.json`, all intermediate parents are either keys in
            // `raw_edges` or terminal `"Object"` (`parent_index == NO_PARENT`).
            let prev = cur;
            cur = self.parent_index[cur as usize];
            if !self.in_raw_745_graph[prev as usize] {
                break;
            }
        }
        false
    }

    #[inline]
    fn static_is_a(&self, actual: &str, requested: &str) -> bool {
        if actual == requested || requested == "Instance" || requested == "Object" {
            return true;
        }
        let Some(&actual_id) = self.id_by_name.get(actual) else {
            return false;
        };
        let Some(&requested_id) = self.id_by_name.get(requested) else {
            return false;
        };
        let mut cur = self.parent_index[actual_id as usize];
        while cur != NO_PARENT {
            if cur == requested_id {
                return true;
            }
            cur = self.parent_index[cur as usize];
        }
        false
    }
}

static STATIC_CLASS_TABLE: OnceLock<StaticClassTable> = OnceLock::new();
static PINNED_ANCESTRY_INDEX: OnceLock<Arc<AncestryIndex>> = OnceLock::new();
static PINNED_RAW_JSON_CACHE: OnceLock<Mutex<Vec<(u64, Box<[u8]>)>>> = OnceLock::new();

#[inline]
fn static_class_table() -> &'static StaticClassTable {
    STATIC_CLASS_TABLE.get_or_init(StaticClassTable::build)
}

/// Sorted `&'static [&'static str]` slice of all creatable 0.745 classes.
#[inline]
pub fn creatable_classes() -> &'static [&'static str] {
    CREATABLE_CLASSES
}

/// Returns `true` in `O(log N)` with `0` heap allocations if `class` is creatable in 0.745.
#[inline]
pub fn is_creatable_class(class: &str) -> bool {
    CREATABLE_CLASSES.binary_search(&class).is_ok()
}

/// Sorted `&'static [&'static str]` slice of client-owned local service classes.
#[inline]
pub fn local_service_classes() -> &'static [&'static str] {
    LOCAL_SERVICE_CLASSES
}

/// Returns `true` in `O(log N)` with `0` heap allocations if `class` is a supported local service.
#[inline]
pub fn is_local_service_class(class: &str) -> bool {
    LOCAL_SERVICE_CLASSES.binary_search(&class).is_ok()
}

/// Sorted `&'static [&'static str]` slice of all `Service`-tagged 0.745 classes.
#[inline]
pub fn service_classes() -> &'static [&'static str] {
    SERVICE_CLASSES
}

/// Returns `true` in `O(log N)` with `0` heap allocations if `class` is a 0.745 engine service.
#[inline]
pub fn is_service_class(class: &str) -> bool {
    SERVICE_CLASSES.binary_search(&class).is_ok()
}

/// Sorted `&'static [&'static str]` slice of all known classes in the pinned 0.745 hierarchy.
#[inline]
pub fn known_classes() -> &'static [&'static str] {
    &static_class_table().sorted_classes
}

/// Returns `true` in `O(1)` with `0` heap allocations if `class` is in the pinned 0.745 hierarchy.
#[inline]
pub fn is_known_class(class: &str) -> bool {
    static_class_table().id_by_name.contains_key(class)
}

/// Returns the direct parent class name in `O(1)` with `0` heap allocations.
#[inline]
pub fn class_parent(class: &str) -> Option<&'static str> {
    let table = static_class_table();
    let &id = table.id_by_name.get(class)?;
    let parent_id = table.parent_index[id as usize];
    (parent_id != NO_PARENT).then(|| table.sorted_classes[parent_id as usize])
}

/// Returns the full borrowed ancestry slice (`[class, parent, ..., "Instance", "Object"]`)
/// in `O(1)` with `0` heap allocations.
#[inline]
pub fn class_ancestry(class: &str) -> Option<&'static [&'static str]> {
    let table = static_class_table();
    let &id = table.id_by_name.get(class)?;
    Some(&table.ancestry_chains[id as usize])
}

/// Lock-free `O(1)` `IsA` query against the pinned 0.745 class hierarchy (`0` heap allocations).
#[inline]
pub fn static_class_is_a(actual: &str, requested: &str) -> bool {
    static_class_table().static_is_a(actual, requested)
}

struct AncestryIndex {
    // Only string parents are accepted. Array-valued parents retain only their
    // string elements, matching runtime/world_bindings.cpp::class_is_a.
    parents: HashMap<String, Vec<String>>,
    cache: Mutex<ClosureCache>,
    is_pinned_745: bool,
}

struct RegistryEntry {
    digest: u64,
    raw_json: Option<(u64, Box<[u8]>)>,
    index: Weak<AncestryIndex>,
}

static CLASS_GRAPH_REGISTRY: OnceLock<Mutex<Vec<RegistryEntry>>> = OnceLock::new();

#[derive(Default)]
struct ClosureCache {
    closures: HashMap<String, HashSet<String>>,
    approximate_bytes: usize,
}

fn pinned_ancestry_index() -> &'static Arc<AncestryIndex> {
    PINNED_ANCESTRY_INDEX.get_or_init(|| {
        let map = crate::runtime_sources::pinned_class_parents_map();
        let mut parents = HashMap::with_capacity(map.len());
        for (class, parent) in map {
            parents.insert(class.clone(), vec![parent.clone()]);
        }
        parents.shrink_to_fit();
        Arc::new(AncestryIndex {
            parents,
            cache: Mutex::new(ClosureCache::default()),
            is_pinned_745: true,
        })
    })
}

impl AncestryIndex {
    fn from_json(bytes: &[u8]) -> Result<Self, ()> {
        if bytes.len() > MAX_CLASS_GRAPH_BYTES {
            return Err(());
        }
        let value: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
        let object = value.as_object().ok_or(())?;
        if object.len() > MAX_CLASS_COUNT {
            return Err(());
        }

        let mut parents = HashMap::with_capacity(object.len());
        for (class, value) in object {
            validate_name(class)?;
            match value {
                Value::String(parent) => {
                    validate_name(parent)?;
                    parents.insert(class.clone(), vec![parent.clone()]);
                }
                Value::Array(entries) => {
                    let count = entries.iter().filter(|e| e.is_string()).count();
                    let mut names = Vec::with_capacity(count);
                    for parent in entries.iter().filter_map(Value::as_str) {
                        validate_name(parent)?;
                        names.push(parent.to_owned());
                    }
                    parents.insert(class.clone(), names);
                }
                // Invalid parent values were ignored by the C++ traversal.
                _ => continue,
            }
        }
        parents.shrink_to_fit();
        Ok(Self {
            parents,
            cache: Mutex::new(ClosureCache::default()),
            is_pinned_745: false,
        })
    }

    fn is_a(&self, actual: &str, requested: &str) -> Result<bool, ()> {
        validate_name(actual)?;
        validate_name(requested)?;
        if self.is_pinned_745 {
            return Ok(static_class_table().raw_745_is_a(actual, requested));
        }
        // Keep the exact fast-path semantics of the C++ helper.
        if actual == requested || requested == "Instance" || requested == "Object" {
            return Ok(true);
        }
        // An actual name absent from the graph has no outgoing edges. The
        // equality fast path above already covered its only possible positive
        // result, so do not retain arbitrary unknown caller-provided names.
        if !self.parents.contains_key(actual) {
            return Ok(false);
        }

        {
            let cache = self.cache.lock().map_err(|_| ())?;
            if let Some(closure) = cache.closures.get(actual) {
                return Ok(closure.contains(requested));
            }
        }

        // Match the C++ worklist traversal: include `actual`, visit each class
        // once (including on cycles), and follow only recognized parent values.
        // Traverse using borrowed `&str` slices first so uncached/oversized
        // closures allocate zero heap `String`s.
        let mut visited: HashSet<&str> = HashSet::with_capacity(8);
        let mut todo: Vec<&str> = Vec::with_capacity(8);
        todo.push(actual);
        while let Some(class) = todo.pop() {
            if !visited.insert(class) {
                continue;
            }
            if let Some(class_parents) = self.parents.get(class) {
                for parent in class_parents {
                    todo.push(parent.as_str());
                }
            }
        }
        let result = visited.contains(requested);

        // Bound retained closures independently of the number of class names
        // queried by scripts. Large closures remain correct but uncached.
        if let Ok(mut cache) = self.cache.lock() {
            // Concurrent queries can compute the same closure before either
            // acquires this lock. Recheck the key while holding it so a race
            // neither replaces the entry nor charges its memory twice.
            if !cache.closures.contains_key(actual) {
                let cost = estimate_borrowed_closure_bytes(actual, &visited);
                if cost <= MAX_CACHED_CLOSURE_BYTES.saturating_sub(cache.approximate_bytes) {
                    let mut owned = HashSet::with_capacity(visited.len());
                    for name in visited {
                        owned.insert(name.to_owned());
                    }
                    cache.approximate_bytes += cost;
                    cache.closures.insert(actual.to_owned(), owned);
                }
            }
        }
        Ok(result)
    }
}

#[inline]
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn parent_digest(parents: &HashMap<String, Vec<String>>) -> u64 {
    let mut class_names: Vec<_> = parents.keys().collect();
    class_names.sort_unstable();
    let mut hasher = DefaultHasher::new();
    class_names.len().hash(&mut hasher);
    for class in class_names {
        class.hash(&mut hasher);
        parents
            .get(class)
            .expect("class key came from this map")
            .hash(&mut hasher);
    }
    hasher.finish()
}

fn lookup_cached_raw_json(bytes: &[u8]) -> Option<Arc<AncestryIndex>> {
    if bytes.len() > MAX_RAW_JSON_CACHE_BYTES {
        return None;
    }
    let raw_digest = hash_bytes(bytes);
    if let Some(cache) = PINNED_RAW_JSON_CACHE.get() {
        if let Ok(entries) = cache.lock() {
            if entries
                .iter()
                .any(|(digest, stored)| *digest == raw_digest && stored.as_ref() == bytes)
            {
                return Some(Arc::clone(pinned_ancestry_index()));
            }
        }
    }
    let registry = CLASS_GRAPH_REGISTRY.get()?;
    let entries = registry.lock().ok()?;
    for entry in entries.iter() {
        if let Some((digest, stored)) = &entry.raw_json {
            if *digest == raw_digest && stored.as_ref() == bytes {
                if let Some(existing) = entry.index.upgrade() {
                    return Some(existing);
                }
            }
        }
    }
    None
}

fn record_pinned_raw_json(bytes: &[u8]) {
    if bytes.len() > MAX_RAW_JSON_CACHE_BYTES {
        return;
    }
    let raw_digest = hash_bytes(bytes);
    let cache = PINNED_RAW_JSON_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut entries) = cache.lock() {
        if entries
            .iter()
            .any(|(digest, stored)| *digest == raw_digest && stored.as_ref() == bytes)
        {
            return;
        }
        if entries.len() < MAX_PINNED_RAW_JSON_VARIANTS {
            entries.push((raw_digest, bytes.into()));
        }
    }
}

#[cfg(test)]
fn intern_index(index: AncestryIndex) -> Arc<AncestryIndex> {
    intern_index_with_raw(index, None)
}

fn intern_index_with_raw(index: AncestryIndex, raw_bytes: Option<&[u8]>) -> Arc<AncestryIndex> {
    let pinned = pinned_ancestry_index();
    if index.parents.len() == pinned.parents.len() && index.parents == pinned.parents {
        if let Some(bytes) = raw_bytes {
            record_pinned_raw_json(bytes);
        }
        return Arc::clone(pinned);
    }

    let digest = parent_digest(&index.parents);
    let registry = CLASS_GRAPH_REGISTRY.get_or_init(|| Mutex::new(Vec::new()));
    let Ok(mut entries) = registry.lock() else {
        // The registry is only an optimization; a poisoned lock must not make
        // a valid World unavailable.
        return Arc::new(index);
    };

    entries.retain(|entry| entry.index.strong_count() != 0);
    for entry in entries.iter_mut().filter(|entry| entry.digest == digest) {
        if let Some(existing) = entry.index.upgrade() {
            // A digest collision cannot cause worlds with different metadata
            // to share their class graph.
            if existing.parents == index.parents {
                if entry.raw_json.is_none() {
                    if let Some(bytes) = raw_bytes.filter(|b| b.len() <= MAX_RAW_JSON_CACHE_BYTES) {
                        entry.raw_json = Some((hash_bytes(bytes), bytes.into()));
                    }
                }
                return existing;
            }
        }
    }

    let shared = Arc::new(index);
    if entries.len() < MAX_SHARED_CLASS_GRAPHS {
        let raw_json = raw_bytes
            .filter(|b| b.len() <= MAX_RAW_JSON_CACHE_BYTES)
            .map(|b| (hash_bytes(b), b.into()));
        entries.push(RegistryEntry {
            digest,
            raw_json,
            index: Arc::downgrade(&shared),
        });
    }
    shared
}

fn estimate_borrowed_closure_bytes(actual: &str, closure: &HashSet<&str>) -> usize {
    closure.iter().fold(
        CACHE_ENTRY_OVERHEAD_BYTES
            .saturating_add(actual.len())
            .saturating_add(CACHE_NAME_OVERHEAD_BYTES),
        |bytes, name| {
            bytes
                .saturating_add(CACHE_NAME_OVERHEAD_BYTES)
                .saturating_add(name.len())
        },
    )
}

#[cfg(test)]
fn estimate_closure_cache_bytes(actual: &str, closure: &HashSet<String>) -> usize {
    closure.iter().fold(
        CACHE_ENTRY_OVERHEAD_BYTES
            .saturating_add(actual.len())
            .saturating_add(CACHE_NAME_OVERHEAD_BYTES),
        |bytes, name| {
            bytes
                .saturating_add(CACHE_NAME_OVERHEAD_BYTES)
                .saturating_add(name.len())
        },
    )
}

fn validate_name(name: &str) -> Result<(), ()> {
    if name.len() > MAX_CLASS_NAME_BYTES || name.contains('\0') {
        Err(())
    } else {
        Ok(())
    }
}

/// Creates an opaque reference to a shared immutable class ancestry index from
/// a UTF-8 JSON object. Equivalent live World graphs may share the index.
///
/// # Safety
/// For nonzero `len`, `json` must point to `len` readable bytes for the duration
/// of this call. The returned non-null pointer must be freed exactly once by
/// `local_rust_class_graph_free` before process shutdown. No Lua pointer is
/// accepted or retained.
#[no_mangle]
pub unsafe extern "C" fn local_rust_class_graph_new(json: *const u8, len: usize) -> *mut c_void {
    catch_unwind(AssertUnwindSafe(|| {
        if json.is_null() || len == 0 || len > MAX_CLASS_GRAPH_BYTES {
            return std::ptr::null_mut();
        }
        // SAFETY: guaranteed by this function's FFI contract; length is bounded.
        let bytes = unsafe { slice::from_raw_parts(json, len) };
        if let Some(cached) = lookup_cached_raw_json(bytes) {
            return Box::into_raw(Box::new(cached)).cast::<c_void>();
        }
        let Ok(index) = AncestryIndex::from_json(bytes) else {
            return std::ptr::null_mut();
        };
        Box::into_raw(Box::new(intern_index_with_raw(index, Some(bytes)))).cast::<c_void>()
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Returns -1 for invalid arguments/errors, 0 when false, and 1 when true.
///
/// # Safety
/// `handle` must be a live pointer returned by `local_rust_class_graph_new` and
/// must not be freed concurrently. For nonzero name lengths, each name pointer
/// must reference that many readable UTF-8 bytes for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn local_rust_class_graph_is_a(
    handle: *mut c_void,
    actual: *const u8,
    actual_len: usize,
    requested: *const u8,
    requested_len: usize,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null()
            || actual.is_null()
            || requested.is_null()
            || actual_len > MAX_CLASS_NAME_BYTES
            || requested_len > MAX_CLASS_NAME_BYTES
        {
            return -1;
        }
        // SAFETY: guaranteed by this function's FFI contract and bounded above.
        let actual = match str::from_utf8(unsafe { slice::from_raw_parts(actual, actual_len) }) {
            Ok(value) => value,
            Err(_) => return -1,
        };
        // SAFETY: guaranteed by this function's FFI contract and bounded above.
        let requested =
            match str::from_utf8(unsafe { slice::from_raw_parts(requested, requested_len) }) {
                Ok(value) => value,
                Err(_) => return -1,
            };
        // SAFETY: caller promises a live handle returned by the constructor.
        let index = unsafe { &*handle.cast::<Arc<AncestryIndex>>() };
        match index.is_a(actual, requested) {
            Ok(true) => 1,
            Ok(false) => 0,
            Err(()) => -1,
        }
    }))
    .unwrap_or(-1)
}

/// Destroys an opaque index. Null is accepted as a no-op.
///
/// # Safety
/// A non-null pointer must be a live pointer returned by
/// `local_rust_class_graph_new`, and it must not be used concurrently.
#[no_mangle]
pub unsafe extern "C" fn local_rust_class_graph_free(handle: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !handle.is_null() {
            // SAFETY: guaranteed by this function's FFI contract; free is once-only.
            drop(unsafe { Box::from_raw(handle.cast::<Arc<AncestryIndex>>()) });
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(json: &str) -> AncestryIndex {
        AncestryIndex::from_json(json.as_bytes()).expect("valid class graph")
    }

    #[test]
    fn handles_equality_special_bases_and_unknown_classes() {
        let graph = index(r#"{"Part":"BasePart","BasePart":"Instance"}"#);
        assert!(graph.is_a("Part", "Part").unwrap());
        assert!(graph.is_a("Part", "Instance").unwrap());
        assert!(graph.is_a("Unknown", "Object").unwrap());
        assert!(!graph.is_a("Unknown", "BasePart").unwrap());
        assert!(!graph.cache.lock().unwrap().closures.contains_key("Unknown"));
    }

    #[test]
    fn handles_multi_parent_and_ignores_non_string_parent_values() {
        let graph = index(
            r#"{"Widget":["GuiObject",7,"LayerCollector"],"GuiObject":"Instance","LayerCollector":"Instance","Bad":false}"#,
        );
        assert!(graph.is_a("Widget", "GuiObject").unwrap());
        assert!(graph.is_a("Widget", "LayerCollector").unwrap());
        assert!(!graph.is_a("Widget", "7").unwrap());
        assert!(!graph.is_a("Bad", "GuiObject").unwrap());
    }

    #[test]
    fn terminates_cycles_and_caches_the_full_closure() {
        let graph = index(r#"{"A":["B","C"],"B":"A","C":"D"}"#);
        assert!(graph.is_a("A", "D").unwrap());
        assert!(graph.is_a("B", "C").unwrap());
        assert!(graph.cache.lock().unwrap().closures.contains_key("A"));
    }

    #[test]
    fn distinct_indexes_do_not_share_metadata_or_cache() {
        let first = index(r#"{"Part":"BasePart"}"#);
        let second = index(r#"{"Part":"GuiObject"}"#);
        assert!(second.cache.lock().unwrap().closures.is_empty());
        assert!(first.is_a("Part", "BasePart").unwrap());
        assert!(!second.is_a("Part", "BasePart").unwrap());
        assert_eq!(first.cache.lock().unwrap().closures.len(), 1);
        assert!(!second
            .cache
            .lock()
            .unwrap()
            .closures
            .get("Part")
            .unwrap()
            .contains("BasePart"));
    }

    #[test]
    fn identical_parent_graphs_share_but_changed_graphs_do_not() {
        let first = intern_index(index(r#"{"A":"B","B":["C","D"]}"#));
        let reordered = intern_index(index(r#"{"B":["C","D"],"A":"B"}"#));
        let changed = intern_index(index(r#"{"A":"Other","B":["C","D"]}"#));

        assert!(Arc::ptr_eq(&first, &reordered));
        assert!(!Arc::ptr_eq(&first, &changed));
        assert!(first.is_a("A", "C").unwrap());
        assert!(!changed.is_a("A", "C").unwrap());
    }

    #[test]
    fn weak_registry_does_not_retain_indexes_and_stays_bounded() {
        let graph = intern_index(index(r#"{"WeakRegistryReleaseProbe":"Parent"}"#));
        let weak = Arc::downgrade(&graph);
        drop(graph);
        assert!(weak.upgrade().is_none());

        let mut live = Vec::new();
        for number in 0..24 {
            let json = format!(r#"{{"BoundedProbe{number}":"Parent{number}"}}"#);
            live.push(intern_index(index(&json)));
        }
        let registry = CLASS_GRAPH_REGISTRY.get().unwrap().lock().unwrap();
        assert!(registry.len() <= MAX_SHARED_CLASS_GRAPHS);
        drop(registry);
        drop(live);
    }

    #[test]
    fn rejects_unbounded_or_invalid_inputs() {
        assert!(AncestryIndex::from_json(&vec![b' '; MAX_CLASS_GRAPH_BYTES + 1]).is_err());
        assert!(AncestryIndex::from_json(b"[]").is_err());
        assert!(index(r#"{"X":"Y"}"#)
            .is_a(&"X".repeat(MAX_CLASS_NAME_BYTES + 1), "Y")
            .is_err());
    }

    #[test]
    fn cache_retention_stays_under_two_mib_and_skips_oversized_closures() {
        let mut parents = HashMap::new();
        let mut names = Vec::new();
        for index in 0..3_000 {
            names.push(format!("{index:04}{}", "x".repeat(896)));
        }
        for pair in names.windows(2) {
            parents.insert(pair[0].clone(), vec![pair[1].clone()]);
        }
        parents.insert(names.last().unwrap().clone(), vec!["Terminal".to_owned()]);
        let graph = AncestryIndex {
            parents,
            cache: Mutex::new(ClosureCache::default()),
            is_pinned_745: false,
        };

        assert!(!graph.is_a(&names[0], "NotPresent").unwrap());
        let cache = graph.cache.lock().unwrap();
        assert!(cache.approximate_bytes <= MAX_CACHED_CLOSURE_BYTES);
        assert!(
            cache.closures.is_empty(),
            "oversized closure must not be retained"
        );
    }

    #[test]
    fn concurrent_queries_charge_an_identical_closure_once() {
        let graph = std::sync::Arc::new(index(r#"{"A":"B","B":"C"}"#));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let graph = graph.clone();
            threads.push(std::thread::spawn(move || {
                assert!(!graph.is_a("A", "Missing").unwrap());
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }

        let cache = graph.cache.lock().unwrap();
        assert_eq!(cache.closures.len(), 1);
        let closure = cache.closures.get("A").unwrap();
        assert_eq!(
            cache.approximate_bytes,
            estimate_closure_cache_bytes("A", closure)
        );
        assert!(cache.approximate_bytes <= MAX_CACHED_CLOSURE_BYTES);
    }

    #[test]
    fn ffi_handle_can_be_created_queried_and_freed() {
        let json = br#"{"Part":"BasePart"}"#;
        // SAFETY: pointers and lengths refer to live byte arrays for each call.
        let handle = unsafe { local_rust_class_graph_new(json.as_ptr(), json.len()) };
        assert!(!handle.is_null());
        let actual = b"Part";
        let requested = b"BasePart";
        // SAFETY: handle came from the constructor and both slices remain live.
        assert_eq!(
            unsafe {
                local_rust_class_graph_is_a(
                    handle,
                    actual.as_ptr(),
                    actual.len(),
                    requested.as_ptr(),
                    requested.len(),
                )
            },
            1
        );
        // SAFETY: this releases the one live handle created above.
        unsafe { local_rust_class_graph_free(handle) };
    }

    #[test]
    fn static_slices_are_sorted_unique_and_match_pinned_745_catalogs() {
        for slice in [
            creatable_classes(),
            local_service_classes(),
            service_classes(),
            known_classes(),
        ] {
            assert!(!slice.is_empty());
            for pair in slice.windows(2) {
                assert!(
                    pair[0] < pair[1],
                    "static slice not strictly sorted: {:?} >= {:?}",
                    pair[0],
                    pair[1]
                );
            }
        }
        for &svc in local_service_classes() {
            assert!(
                is_service_class(svc),
                "local service {svc} must be in service_classes()"
            );
            assert!(is_local_service_class(svc));
        }
        assert!(!is_local_service_class("Part"));
        assert!(!is_service_class("Part"));
        assert!(is_service_class("Workspace"));
        assert!(is_service_class("Players"));
        assert!(is_service_class("RunService"));

        let constructors: Value = serde_json::from_str(include_str!(
            "../../runtime/class-constructors-745.json"
        ))
        .expect("pinned class-constructors-745.json");
        let classes = constructors["classes"].as_object().unwrap();
        let mut expected_creatable: Vec<&str> = classes
            .iter()
            .filter_map(|(name, desc)| {
                (desc.get("creatable").and_then(Value::as_bool) == Some(true))
                    .then_some(name.as_str())
            })
            .collect();
        expected_creatable.sort_unstable();
        assert_eq!(creatable_classes(), expected_creatable.as_slice());
        for (name, desc) in classes {
            let expected = desc.get("creatable").and_then(Value::as_bool) == Some(true);
            assert_eq!(is_creatable_class(name), expected, "creatable mismatch: {name}");
        }
        assert!(!is_creatable_class("DataModel"));
        assert!(!is_creatable_class("NotARealClass"));
    }

    #[test]
    fn pinned_745_fast_path_matches_uncached_ancestry_for_all_class_pairs() {
        let parents_value = crate::runtime_sources::pinned_class_parents_value();
        let json_bytes = serde_json::to_vec(parents_value).unwrap();
        let uncached = AncestryIndex::from_json(&json_bytes).expect("valid 745 json");
        assert!(!uncached.is_pinned_745);

        let pinned = pinned_ancestry_index();
        assert!(pinned.is_pinned_745);

        let mut probe_names: Vec<&str> = known_classes().to_vec();
        probe_names.extend(["UnknownClass", "CustomWidget", ""]);

        for &actual in &probe_names {
            for &requested in &probe_names {
                assert_eq!(
                    pinned.is_a(actual, requested),
                    uncached.is_a(actual, requested),
                    "mismatch for ({actual:?}, {requested:?})"
                );
            }
        }
        // Pinned graph queries must never populate or lock ClosureCache.
        assert!(pinned.cache.lock().unwrap().closures.is_empty());

        // Verify FFI raw-JSON fast path reuses the pinned Arc without reparsing.
        let h1 = unsafe { local_rust_class_graph_new(json_bytes.as_ptr(), json_bytes.len()) };
        let h2 = unsafe { local_rust_class_graph_new(json_bytes.as_ptr(), json_bytes.len()) };
        assert!(!h1.is_null() && !h2.is_null());
        let arc1 = unsafe { &*h1.cast::<Arc<AncestryIndex>>() };
        let arc2 = unsafe { &*h2.cast::<Arc<AncestryIndex>>() };
        assert!(Arc::ptr_eq(arc1, pinned));
        assert!(Arc::ptr_eq(arc2, pinned));
        unsafe {
            local_rust_class_graph_free(h1);
            local_rust_class_graph_free(h2);
        }

        // Verify static hierarchy helpers.
        assert_eq!(class_parent("Part"), Some("FormFactorPart"));
        assert_eq!(
            class_ancestry("Part"),
            Some(
                &[
                    "Part",
                    "FormFactorPart",
                    "BasePart",
                    "PVInstance",
                    "Instance",
                    "Object"
                ][..]
            )
        );
        assert!(static_class_is_a("MeshPart", "BasePart"));
        assert!(static_class_is_a("GlobalSettings", "ServiceProvider"));
        assert!(!static_class_is_a("Part", "GuiObject"));
    }
}
