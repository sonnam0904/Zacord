#!/usr/bin/env bash
# Tính phiên bản kế tiếp theo Conventional Commits (dùng trong CI .github/workflows/release.yml).
#
#   next-version.sh <phiên-bản-hiện-tại> <git-range>     vd: next-version.sh 0.2.5 abc123..def456
#   next-version.sh <phiên-bản-hiện-tại> --bump <major|minor|patch>
#
# In ra: "<bump> <phiên-bản-mới>" (vd "minor 0.3.0"), hoặc "none <phiên-bản-hiện-tại>" nếu không có
# commit nào cần phát hành.
#   feat: …                          → minor
#   fix: … / perf: …                 → patch
#   <type>!: …  hoặc  "BREAKING CHANGE:" trong thân commit → major
#   docs/chore/ci/style/refactor/test/build: …  → không phát hành
# Commit do chính CI tạo ("chore(release): …") bị bỏ qua.
set -euo pipefail

CUR="$1"; shift
SEMVER_RE='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z.-]+)?$'
[[ "$CUR" =~ $SEMVER_RE ]] || { echo "phiên bản hiện tại không đúng SemVer: $CUR" >&2; exit 1; }
MAJOR="${BASH_REMATCH[1]}" MINOR="${BASH_REMATCH[2]}" PATCH="${BASH_REMATCH[3]}"

rank() { case "$1" in major) echo 3 ;; minor) echo 2 ;; patch) echo 1 ;; *) echo 0 ;; esac; }

BUMP=none
if [ "${1:-}" = "--bump" ]; then
	BUMP="$2"
else
	RANGE="$1"
	# Mỗi commit: tiêu đề + thân, ngăn bởi NUL.
	while IFS= read -r -d '' msg; do
		# git log chèn "\n" giữa các bản ghi → bỏ khoảng trắng / xuống dòng ở đầu trước khi lấy tiêu đề.
		msg="${msg#"${msg%%[![:space:]]*}"}"
		subject="${msg%%$'\n'*}"
		[[ "$subject" =~ ^chore\(release\) ]] && continue
		this=none
		if [[ "$subject" =~ ^[a-zA-Z]+(\([^\)]*\))?!: ]] || [[ "$msg" == *"BREAKING CHANGE:"* || "$msg" == *"BREAKING-CHANGE:"* ]]; then
			this=major
		elif [[ "$subject" =~ ^feat(\([^\)]*\))?: ]]; then
			this=minor
		elif [[ "$subject" =~ ^(fix|perf)(\([^\)]*\))?: ]]; then
			this=patch
		fi
		if [ "$(rank "$this")" -gt "$(rank "$BUMP")" ]; then BUMP="$this"; fi
	done < <(git log --format='%B%x00' "$RANGE")
fi

case "$BUMP" in
	major) echo "major $((MAJOR + 1)).0.0" ;;
	minor) echo "minor $MAJOR.$((MINOR + 1)).0" ;;
	patch) echo "patch $MAJOR.$MINOR.$((PATCH + 1))" ;;
	none)  echo "none $CUR" ;;
	*) echo "bump không hợp lệ: $BUMP" >&2; exit 1 ;;
esac
