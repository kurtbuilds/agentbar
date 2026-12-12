#!/usr/bin/env bash
# Prints a Sparkle appcast with one item: the release it describes.
#
#   scripts/write-appcast.sh --version X.Y.Z --build N --url ZIP_URL \
#     --signature 'sparkle:edSignature="…" length="…"'   (sign_update's output)
set -euo pipefail

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) version="$2"; shift 2 ;;
    --build) build="$2"; shift 2 ;;
    --url) url="$2"; shift 2 ;;
    --signature) signature="$2"; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

cat <<XML
<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle">
  <channel>
    <title>AgentBar</title>
    <item>
      <title>AgentBar ${version}</title>
      <pubDate>$(LC_ALL=C date -u "+%a, %d %b %Y %H:%M:%S +0000")</pubDate>
      <sparkle:version>${build}</sparkle:version>
      <sparkle:shortVersionString>${version}</sparkle:shortVersionString>
      <sparkle:minimumSystemVersion>26.0</sparkle:minimumSystemVersion>
      <enclosure url="${url}" type="application/octet-stream" ${signature} />
    </item>
  </channel>
</rss>
XML
