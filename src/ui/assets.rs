//! The images the app draws: Lucide icons (gpui-component's, and more from the
//! full set), the app's own mark, and the logos of the agents (from Simple
//! Icons, CC0), drawn in the theme's colors.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

use ar_agents::AgentKind;

/// The app's mark: an A of three connected nodes, one color. Swap the file to
/// change it; the window and app icons in `data/icons` draw the same shape.
const APP_MARK: (&str, &[u8]) = ("icons/app/mark.svg", include_bytes!("../../assets/icons/app/mark.svg"));

const AGENT_LOGOS: [(&str, &[u8]); 2] = [
    ("icons/agents/claude.svg", include_bytes!("../../assets/icons/agents/claude.svg")),
    ("icons/agents/codex.svg", include_bytes!("../../assets/icons/agents/codex.svg")),
];

/// The hosts' logos (Simple Icons, CC0), one color, drawn in the theme's colors.
const HOST_LOGOS: [(&str, &[u8]); 2] = [
    ("icons/hosts/linear.svg", include_bytes!("../../assets/icons/hosts/linear.svg")),
    ("icons/hosts/github.svg", include_bytes!("../../assets/icons/hosts/github.svg")),
];

// Lucide icons beyond the ones gpui-component bundles, for `gpui_kit_assets::IconName`.
gpui_kit_assets::icon_assets!(
    ExtraIcons,
    [
        Archive,
        ArchiveRestore,
        AtSign,
        Boxes,
        Brain,
        CalendarCheck,
        CalendarClock,
        CalendarDays,
        CalendarPlus,
        Circle,
        CircleCheck,
        CircleDashed,
        CircleDot,
        CirclePause,
        CircleSlash,
        CircleUser,
        Clock,
        CloudCheck,
        Columns2,
        CornerDownRight,
        Crown,
        Download,
        Expand,
        FastForward,
        ExternalLink,
        Eye,
        FileDiff,
        FilePlus,
        FoldVertical,
        FolderGit2,
        FolderPlus,
        FolderTree,
        FolderX,
        GitBranch,
        GitCommitVertical,
        GitCompareArrows,
        GitMerge,
        GitPullRequest,
        GitPullRequestArrow,
        GitPullRequestClosed,
        HardDrive,
        Hash,
        House,
        Image,
        Info,
        Keyboard,
        Link,
        List,
        ListChecks,
        ListFilter,
        ListPlus,
        ListTree,
        Maximize2,
        MessageCircleQuestionMark,
        MessageSquare,
        MessageSquareDashed,
        MessageSquarePlus,
        MessageSquareText,
        MessagesSquare,
        MicOff,
        Minimize2,
        Minus,
        Network,
        OctagonPause,
        Palette,
        PanelLeftClose,
        PanelLeftOpen,
        Paperclip,
        Pencil,
        Pin,
        PinOff,
        Repeat,
        Plug,
        RotateCcw,
        Rows2,
        Shrink,
        Shuffle,
        SignalHigh,
        SignalLow,
        SignalMedium,
        Sparkles,
        SquareCheck,
        SquareKanban,
        SquarePen,
        SquareSlash,
        Terminal,
        TextQuote,
        TimerReset,
        Trash,
        UserPen,
        UserPlus,
        X,
        Zap
    ]
);

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == APP_MARK.0 {
            return Ok(Some(Cow::Borrowed(APP_MARK.1)));
        }
        if let Some((_, bytes)) = AGENT_LOGOS.iter().find(|(logo, _)| *logo == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some((_, bytes)) = HOST_LOGOS.iter().find(|(logo, _)| *logo == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(icon) = ExtraIcons.load(path)? {
            return Ok(Some(icon));
        }
        gpui_kit_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit_assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.extend(APP_MARK.0.starts_with(path).then(|| APP_MARK.0.into()));
        paths.extend(AGENT_LOGOS.iter().filter(|(logo, _)| logo.starts_with(path)).map(|(logo, _)| (*logo).into()));
        paths.extend(HOST_LOGOS.iter().filter(|(logo, _)| logo.starts_with(path)).map(|(logo, _)| (*logo).into()));
        Ok(paths)
    }
}

/// The app's mark, in the text color.
pub fn app_mark() -> gpui_component::Icon {
    gpui_component::Icon::empty().path(APP_MARK.0)
}

/// The color of the agent's logo, when its brand has one; otherwise the logo
/// takes the text color.
pub fn agent_color(kind: AgentKind) -> Option<gpui::Hsla> {
    match kind {
        // Claude's terracotta.
        AgentKind::Claude => Some(gpui::rgb(0xD9_77_57).into()),
        AgentKind::Codex => None,
    }
}

/// The agent's logo, in its brand's color.
pub fn agent_icon(kind: AgentKind) -> gpui_component::Icon {
    let icon = gpui_component::Icon::empty().path(agent_logo(kind));
    match agent_color(kind) {
        Some(color) => gpui::Styled::text_color(icon, color),
        None => icon,
    }
}

/// The host's logo, in the text color (the caller mutes or tints it).
pub fn host_icon(host: ar_tasks::Host) -> gpui_component::Icon {
    gpui_component::Icon::empty().path(match host {
        ar_tasks::Host::Linear => HOST_LOGOS[0].0,
        ar_tasks::Host::Github => HOST_LOGOS[1].0,
    })
}

/// The path of the agent's logo, for `Icon::path`.
pub fn agent_logo(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => AGENT_LOGOS[0].0,
        AgentKind::Codex => AGENT_LOGOS[1].0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_agent_has_a_logo_and_icons_load() {
        for kind in AgentKind::ALL {
            assert!(matches!(Assets.load(agent_logo(kind)), Ok(Some(bytes)) if bytes.starts_with(b"<svg")));
        }
        assert!(matches!(Assets.load(APP_MARK.0), Ok(Some(bytes)) if bytes.starts_with(b"<svg")));
        assert!(matches!(Assets.load("icons/folder.svg"), Ok(Some(_))));
        assert!(matches!(Assets.load(&gpui_kit_assets::IconName::GitBranch.path()), Ok(Some(_))));
    }
}
