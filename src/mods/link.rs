//! Project page links pasted into the search field.
//!
//! Users often already have a mod's page open in a browser
//! (`https://www.curseforge.com/minecraft/mc-mods/minecolonies`,
//! `https://modrinth.com/mod/sodium`). [`parse_project_link`] recognises
//! such a link (with or without `https://`, `www.` or trailing
//! `/files/…` / `/version/…` parts) and extracts the site, the kind of
//! project the page is for and the project's slug or id, so
//! [`crate::mods::catalog::Catalog::search`] can look that one project up
//! directly instead of running a text search for the URL.
//!
//! Links to other sites (GitHub, Planet Minecraft, …) are still
//! recognised as links; the catalog then searches for the name the link
//! contains (see [`ProjectLink::search_words`]).

use url::Url;

/// Which site a link points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkSite {
    Modrinth,
    CurseForge,
    /// Any other website (the host name, without `www.`).
    Other(String),
}

impl LinkSite {
    /// The catalog source badge for this site, when it has one.
    pub fn source_name(&self) -> Option<&'static str> {
        match self {
            LinkSite::Modrinth => Some("Modrinth"),
            LinkSite::CurseForge => Some("CurseForge"),
            LinkSite::Other(_) => None,
        }
    }

    /// Human name for messages.
    pub fn label(&self) -> &str {
        match self {
            LinkSite::Modrinth => "Modrinth",
            LinkSite::CurseForge => "CurseForge",
            LinkSite::Other(host) => host,
        }
    }
}

/// What kind of project a page is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Mod,
    ResourcePack,
    /// A project type the app cannot add from the browser (modpack,
    /// shader pack, world, data pack, plugin…): its human name.
    Unsupported(&'static str),
    /// The link does not tell (e.g. `modrinth.com/project/…`,
    /// `curseforge.com/projects/…`); the API answer decides.
    Unknown,
}

impl LinkKind {
    /// Human name with an article: "a mod", "a modpack".
    pub fn with_article(self) -> String {
        let name = match self {
            LinkKind::Mod => "mod",
            LinkKind::ResourcePack => "resource pack",
            LinkKind::Unsupported(name) => name,
            LinkKind::Unknown => "project",
        };
        let article = if name.starts_with(['a', 'e', 'i', 'o', 'u']) {
            "an"
        } else {
            "a"
        };
        format!("{article} {name}")
    }
}

/// A recognised project link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLink {
    pub site: LinkSite,
    pub kind: LinkKind,
    /// The project's slug (`"minecolonies"`) or id (Modrinth `"AANobbMI"`,
    /// CurseForge `"245506"`). Empty when the link names no project
    /// (e.g. a site's front page).
    pub project: String,
    /// `project` is a CurseForge numeric project id (from
    /// `curseforge.com/projects/{id}`), not a slug.
    pub numeric_id: bool,
}

impl ProjectLink {
    /// The project slug as search words: `"just-enough-items"` →
    /// `"just enough items"` (used when the link cannot be looked up
    /// directly).
    pub fn search_words(&self) -> String {
        self.project
            .split(['-', '_', '+', '.'])
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Modrinth URL path types → kind.
fn modrinth_kind(segment: &str) -> Option<LinkKind> {
    Some(match segment {
        "mod" => LinkKind::Mod,
        "resourcepack" => LinkKind::ResourcePack,
        "project" => LinkKind::Unknown,
        // Plugin pages are often also mods (same project, several
        // types); let the API's project type decide.
        "plugin" => LinkKind::Unknown,
        "modpack" => LinkKind::Unsupported("modpack"),
        "shader" => LinkKind::Unsupported("shader pack"),
        "datapack" => LinkKind::Unsupported("data pack"),
        _ => return None,
    })
}

/// CurseForge `/minecraft/{class}/…` path segments → kind.
fn curseforge_kind(segment: &str) -> Option<LinkKind> {
    Some(match segment {
        "mc-mods" => LinkKind::Mod,
        "texture-packs" => LinkKind::ResourcePack,
        "modpacks" => LinkKind::Unsupported("modpack"),
        "shaders" => LinkKind::Unsupported("shader pack"),
        "worlds" => LinkKind::Unsupported("world"),
        "data-packs" => LinkKind::Unsupported("data pack"),
        "bukkit-plugins" => LinkKind::Unsupported("server plugin"),
        "customization" => LinkKind::Unsupported("customization"),
        "mc-addons" => LinkKind::Unsupported("add-on"),
        _ => return None,
    })
}

/// Every link in `text`, when it holds nothing else. Links may follow each
/// other without a space, as when one is pasted behind another.
pub fn parse_project_links(text: &str) -> Vec<ProjectLink> {
    let text = text
        .replace("https://", " https://")
        .replace("http://", " http://");
    let mut links: Vec<ProjectLink> = Vec::new();
    for word in text
        .split([' ', '\t', '\n', '\r', ','])
        .filter(|w| !w.is_empty())
    {
        match parse_project_link(word) {
            Some(link) if links.contains(&link) => {}
            Some(link) => links.push(link),
            None => return Vec::new(),
        }
    }
    links
}

/// Parse `text` as a link. `None` when it does not look like a URL at all
/// (plain search words — the usual case — always give `None`).
pub fn parse_project_link(text: &str) -> Option<ProjectLink> {
    let text = text.trim();
    if text.is_empty() || text.contains(char::is_whitespace) {
        return None;
    }
    let url = if text.contains("://") {
        Url::parse(text).ok()?
    } else {
        // "modrinth.com/mod/sodium", "www.curseforge.com/…": the first
        // path segment must look like a host name.
        let host = text.split('/').next()?;
        if !text.contains('/') || !host.contains('.') || host.starts_with('.') {
            return None;
        }
        // "1.21.1/…" is not a host.
        if host.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return None;
        }
        Url::parse(&format!("https://{text}")).ok()?
    };
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    let segments: Vec<String> = url
        .path_segments()
        .map(|s| s.filter(|s| !s.is_empty()).map(percent_decode).collect())
        .unwrap_or_default();
    let seg = |i: usize| segments.get(i).map(String::as_str).unwrap_or("");

    if host == "modrinth.com" || host.ends_with(".modrinth.com") {
        let (kind, project) = if host == "api.modrinth.com" {
            // api.modrinth.com/v2/project/{id|slug}[/…]
            let at = segments.iter().position(|s| s == "project")?;
            (LinkKind::Unknown, seg(at + 1))
        } else if host == "cdn.modrinth.com" {
            // cdn.modrinth.com/data/{project id}/versions/…
            if seg(0) != "data" {
                return None;
            }
            (LinkKind::Unknown, seg(1))
        } else {
            match modrinth_kind(seg(0)) {
                Some(kind) => (kind, seg(1)),
                None => (LinkKind::Unknown, ""),
            }
        };
        return Some(ProjectLink {
            site: LinkSite::Modrinth,
            kind,
            project: project.to_string(),
            numeric_id: false,
        });
    }

    if host == "curseforge.com" || host.ends_with(".curseforge.com") {
        let mut link = ProjectLink {
            site: LinkSite::CurseForge,
            kind: LinkKind::Unknown,
            project: String::new(),
            numeric_id: false,
        };
        if seg(0) == "projects" {
            // curseforge.com/projects/{id} (CurseForge's own short link)
            // or the old minecraft.curseforge.com/projects/{slug}.
            link.project = seg(1).to_string();
            link.numeric_id =
                !link.project.is_empty() && link.project.chars().all(|c| c.is_ascii_digit());
        } else if seg(0) == "minecraft" {
            if let Some(kind) = curseforge_kind(seg(1)) {
                link.kind = kind;
                link.project = seg(2).to_string();
            }
        } else if let Some(kind) = curseforge_kind(seg(0)) {
            // Old subdomain links: minecraft.curseforge.com/mc-mods/{slug}.
            link.kind = kind;
            link.project = seg(1).to_string();
        }
        return Some(link);
    }

    // Any other site: guess the project name from the path.
    let project = if host == "github.com" || host == "gitlab.com" {
        seg(1)
    } else {
        segments
            .iter()
            .rev()
            .map(String::as_str)
            .find(|s| is_name_like(s))
            .unwrap_or("")
    };
    Some(ProjectLink {
        site: LinkSite::Other(host),
        kind: LinkKind::Unknown,
        project: strip_file_suffix(project).to_string(),
        numeric_id: false,
    })
}

/// A path segment that can be a project name (not a number, not a
/// generic word such as "files" or "download").
fn is_name_like(segment: &str) -> bool {
    const GENERIC: &[&str] = &[
        "files",
        "file",
        "download",
        "downloads",
        "releases",
        "release",
        "versions",
        "version",
        "tree",
        "blob",
        "main",
        "master",
        "latest",
        "mod",
        "mods",
        "minecraft",
        "index",
        "description",
        "changelog",
        "gallery",
    ];
    !segment.is_empty()
        && !segment.chars().all(|c| c.is_ascii_digit())
        && segment.chars().any(char::is_alphabetic)
        && !GENERIC.contains(&segment.to_ascii_lowercase().as_str())
}

/// `"sodium.html"` → `"sodium"`.
fn strip_file_suffix(name: &str) -> &str {
    for suffix in [".html", ".htm", ".php", ".jar"] {
        if let Some(stem) = name.strip_suffix(suffix) {
            return stem;
        }
    }
    name
}

fn percent_decode(segment: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", segment.replace('+', "%2B")).as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| segment.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(text: &str) -> ProjectLink {
        parse_project_link(text).unwrap_or_else(|| panic!("{text:?} should parse"))
    }

    #[test]
    fn several_links_are_read_at_once() {
        let projects = |text: &str| -> Vec<String> {
            let links = parse_project_links(text).into_iter();
            links.map(|link| link.project).collect()
        };
        let curseforge = "https://www.curseforge.com/minecraft/mc-mods/jei";
        assert_eq!(
            projects(&format!(
                "modrinth.com/mod/sodium, {curseforge}\n{curseforge}"
            )),
            ["sodium", "jei"]
        );
        // Pasted right behind the previous one.
        assert_eq!(
            projects(&format!("https://modrinth.com/mod/sodium{curseforge}")),
            ["sodium", "jei"]
        );
        assert!(projects("sodium and modrinth.com/mod/jei").is_empty());
        assert!(projects("  ").is_empty());
    }

    #[test]
    fn plain_search_words_are_not_links() {
        for text in [
            "",
            "sodium",
            "just enough items",
            "1.21.1",
            "create/addons",
            "1.21/forge",
            "ftp://modrinth.com/mod/sodium",
            "mailto:me@example.com",
        ] {
            assert_eq!(parse_project_link(text), None, "{text:?}");
        }
    }

    #[test]
    fn curseforge_mod_pages() {
        let expected = ProjectLink {
            site: LinkSite::CurseForge,
            kind: LinkKind::Mod,
            project: "minecolonies".into(),
            numeric_id: false,
        };
        for text in [
            "https://www.curseforge.com/minecraft/mc-mods/minecolonies",
            "https://www.curseforge.com/minecraft/mc-mods/minecolonies/",
            "  www.curseforge.com/minecraft/mc-mods/minecolonies  ",
            "curseforge.com/minecraft/mc-mods/minecolonies/files/6036531",
            "https://www.curseforge.com/minecraft/mc-mods/minecolonies?page=2#top",
            "https://legacy.curseforge.com/minecraft/mc-mods/minecolonies",
            "http://minecraft.curseforge.com/mc-mods/minecolonies",
        ] {
            assert_eq!(link(text), expected, "{text:?}");
        }
    }

    #[test]
    fn curseforge_other_page_types() {
        let pack = link("https://www.curseforge.com/minecraft/texture-packs/faithful-32x");
        assert_eq!(pack.kind, LinkKind::ResourcePack);
        assert_eq!(pack.project, "faithful-32x");
        let modpack = link("https://www.curseforge.com/minecraft/modpacks/all-the-mods-10");
        assert_eq!(modpack.kind, LinkKind::Unsupported("modpack"));
        let short = link("https://www.curseforge.com/projects/245506");
        assert_eq!(short.kind, LinkKind::Unknown);
        assert_eq!(short.project, "245506");
        assert!(short.numeric_id);
        let old = link("https://minecraft.curseforge.com/projects/minecolonies");
        assert_eq!(old.project, "minecolonies");
        assert!(!old.numeric_id);
        let front = link("https://www.curseforge.com/minecraft");
        assert_eq!(front.project, "");
    }

    #[test]
    fn modrinth_pages() {
        let sodium = link("https://modrinth.com/mod/sodium");
        assert_eq!(sodium.site, LinkSite::Modrinth);
        assert_eq!(sodium.kind, LinkKind::Mod);
        assert_eq!(sodium.project, "sodium");
        assert_eq!(
            link("modrinth.com/mod/sodium/version/mc1.21.1-0.6.0-fabric"),
            sodium
        );
        assert_eq!(link("https://www.modrinth.com/mod/sodium/versions"), sodium);
        let pack = link("https://modrinth.com/resourcepack/fresh-animations");
        assert_eq!(pack.kind, LinkKind::ResourcePack);
        assert_eq!(
            link("https://modrinth.com/shader/complementary-reimagined").kind,
            LinkKind::Unsupported("shader pack")
        );
        assert_eq!(
            link("https://modrinth.com/plugin/luckperms").kind,
            LinkKind::Unknown
        );
        let by_id = link("https://modrinth.com/project/AANobbMI");
        assert_eq!(
            (by_id.kind, by_id.project.as_str()),
            (LinkKind::Unknown, "AANobbMI")
        );
        let api = link("https://api.modrinth.com/v2/project/sodium/version");
        assert_eq!(api.project, "sodium");
        let cdn = link("https://cdn.modrinth.com/data/AANobbMI/versions/abc/sodium.jar");
        assert_eq!(cdn.project, "AANobbMI");
        assert_eq!(link("https://modrinth.com/mods?q=sodium").project, "");
    }

    #[test]
    fn other_sites_guess_the_name() {
        let gh = link("https://github.com/CaffeineMC/sodium-fabric/releases");
        assert_eq!(gh.site, LinkSite::Other("github.com".into()));
        assert_eq!(gh.search_words(), "sodium fabric");
        let pmc = link("https://www.planetminecraft.com/mod/just-enough-items/download/");
        assert_eq!(pmc.site, LinkSite::Other("planetminecraft.com".into()));
        assert_eq!(pmc.project, "just-enough-items");
        assert_eq!(pmc.search_words(), "just enough items");
        assert_eq!(link("https://example.com/files/12345").project, "");
    }

    #[test]
    fn kind_articles() {
        assert_eq!(LinkKind::Mod.with_article(), "a mod");
        assert_eq!(LinkKind::Unsupported("add-on").with_article(), "an add-on");
        assert_eq!(LinkKind::Unsupported("modpack").with_article(), "a modpack");
    }
}
