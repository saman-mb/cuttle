use rust_embed::Embed;

#[derive(Embed)]
#[folder = "assets/dashboard/templates/"]
pub struct DashboardTemplates;

#[derive(Embed)]
#[folder = "assets/dashboard/static/"]
pub struct DashboardStatic;

#[derive(Embed)]
#[folder = "skills/"]
pub struct SkillsAssets;

#[derive(Embed)]
#[folder = "assets/harness/"]
pub struct HarnessAssets;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_assets_are_embedded() {
        assert!(DashboardTemplates::get("index.html").is_some());
        assert!(DashboardStatic::get("dashboard.js").is_some());
        assert!(HarnessAssets::get("pi_router.ts").is_some());
        assert!(SkillsAssets::get("cuttle-setup/SKILL.md").is_some());
        assert!(SkillsAssets::get("cuttle-swarm/SKILL.md").is_some());
        assert!(SkillsAssets::get("cuttle-dream/SKILL.md").is_some());
    }
}
