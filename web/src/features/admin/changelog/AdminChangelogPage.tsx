import { BookOpen, GitBranch } from "lucide-react";
import { changelogReleases } from "./releases";
import { ChangelogReleaseCard } from "./ChangelogReleaseCard";

export function AdminChangelogPage() {
  const latestRelease = changelogReleases[0];
  const currentVersion = latestRelease.version.includes("~")
    ? (latestRelease.version.split("~").at(-1) ?? latestRelease.version)
    : latestRelease.version;

  return (
    <div className="lux-admin-page lux-changelog-page">
      <header className="lux-changelog-header">
        <div className="lux-changelog-header-mark" aria-hidden="true"><BookOpen size={21} /></div>
        <div>
          <span className="lux-eyebrow">项目历史</span>
          <h1>更新日志</h1>
          <p>每个版本改了什么，都记在这里。</p>
        </div>
        <div className="lux-changelog-current" aria-label={`当前版本 ${currentVersion}`}>
          <span>当前版本</span>
          <strong>v{currentVersion}</strong>
          <small>{latestRelease.date}</small>
        </div>
      </header>

      <div className="lux-changelog-intro">
        <div className="lux-changelog-intro-line" aria-hidden="true"><GitBranch size={16} /></div>
        <p>从 <strong>0.0.1~1.0.0</strong> 起步，按版本倒序整理项目主要的用户可见变化，条目按 git-cz 类型标注。</p>
        <span>{changelogReleases.length} 个版本</span>
      </div>

      <div className="lux-changelog-timeline">
        {changelogReleases.map((release) => (
          <ChangelogReleaseCard key={release.version} release={release} />
        ))}
      </div>

      <p className="lux-changelog-note">日志根据仓库源码版本记录整理，日期不等同于各渠道的正式发布日期。</p>
    </div>
  );
}
