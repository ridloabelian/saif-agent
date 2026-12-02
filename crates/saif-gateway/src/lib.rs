pub mod api_server;
pub mod discord;
pub mod guards;
pub mod identity;
mod live_turn;
pub mod multiplex;
pub mod platforms;
pub mod slack;
pub mod streaming;
pub mod telegram;
pub mod whatsapp;

pub use api_server::{build_gateway_router, GatewayHttpState};
pub use discord::{
    DiscordGatewayAdapter, DISCORD_DEFAULT_API_BASE, DISCORD_DEFAULT_GATEWAY_URL,
    DISCORD_DEFAULT_INTENTS,
};
pub use guards::{
    extract_approval_request_id, extract_steer_text, format_approval_prompt,
    register_approval_notifier, ActiveTurnHandle, ApprovalControlCallback, ApprovalHooks,
    ApprovalNotifierCallback, BusyDecision, BusyMessageGuard, ControlCommand,
};
pub use identity::{resolve_identity, RoutingIdentity};
pub use multiplex::{
    converge_multiplex_migration, render_service_unit, GatewayMultiplexer, MigrationManifest,
    MultiplexOutcome, ProfileGatewaySlot, ServiceKind,
};
pub use platforms::{
    build_outbound_request, builtin_platform_specs, chunk_for_platform, get_platform_spec,
    parse_inbound_webhook, InboundPlatformEvent, OutboundHttpSpec, PlatformSpec,
};
pub use slack::{SlackSocketAdapter, SLACK_DEFAULT_API_BASE};
pub use streaming::{DeliveryAction, StreamDraftController};
pub use telegram::TelegramAdapter;
pub use whatsapp::{hmac_sha256, verify_webhook_challenge, verify_whatsapp_signature};
