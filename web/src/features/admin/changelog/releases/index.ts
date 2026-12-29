import type { ChangelogRelease } from "../types";
import { changelogReleases10 } from "./v1-0";

/** 版本条目按发布顺序倒序排列，最新版本在最前。 */
export const changelogReleases: ChangelogRelease[] = [
  ...changelogReleases10,
];
