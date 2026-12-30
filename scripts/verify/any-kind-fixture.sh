#!/usr/bin/env bash
# Fixture for scripts/verify/any-kind.mjs: a signed three-level course that
# lists a video, a poll, an app and an article, plus the media it points at.
# Fresh throwaway key; nothing is published.
# Usage: any-kind-fixture.sh DIR  → DIR/syn.jsonl, DIR/pub, DIR/media/
set -euo pipefail
D=${1:?dir}; mkdir -p "$D/media"; M=http://localhost:8199
ffmpeg -v error -y -f lavfi -i testsrc=duration=4:size=320x180:rate=15 -pix_fmt yuv420p -movflags +faststart "$D/media/clip.mp4"
ffmpeg -v error -y -i "$D/media/clip.mp4" -frames:v 1 "$D/media/p.jpg"
printf 'WEBVTT\n\n00:00.000 --> 00:04.000\nHello captions\n' > "$D/media/c.vtt"
K=$(nak key generate); P=$(nak key public "$K"); echo "$P" > "$D/pub"
E() { nak event --sec "$K" "$@" </dev/null 2>/dev/null | tee -a "$D/syn.jsonl"; }
: > "$D/syn.jsonl"
V=$(E -k 21 -c "The full video" -t title="All parts" -t "imeta=url $M/clip.mp4;m video/mp4;image $M/p.jpg;dim 320x180;duration 4" -t "text-track=$M/c.vtt;captions;en" | jq -r .id)
Q=$(E -k 1068 -c "What is a relay?" -t "option=0;A server" -t "option=1;A race" | jq -r .id)
E -k 34235 -d clip2 -c "Broken one" -t title="Broken clip" -t "imeta=url $M/nope.mp4;m video/mp4" >/dev/null
E -k 35130 -d app -c '<html>raw</html>' -t title="Some app" -t summary="An app" >/dev/null
E -k 30023 -d notes -t title="Notes" -c "See [the poll](nostr:$(nak encode nevent "$Q")) and [a site](https://example.com/page) here." >/dev/null
E -k 30040 -d step -t title="Step one" -t "e=$V;;$P" -t "a=30023:$P:notes" -t "a=34235:$P:clip2" -t "a=35130:$P:app" -t "e=$Q;;$P" -t "e=$(printf 'cd%.0s' {1..32})" >/dev/null
E -k 30040 -d module -t title="Module" -t "a=30040:$P:step" >/dev/null
E -k 30040 -d course -t title="Synthetic course" -t "a=30040:$P:module" >/dev/null
E -k 0 -c '{"name":"fixture"}' >/dev/null
echo "30040:$P:course"
