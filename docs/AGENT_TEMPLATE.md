# 🤖 Rook AI Agent — Project Context

> Auto-generated agent briefing for Rook video editor projects.
> The agent reads this file at session start to understand the project,
> available tools, and best practices.

---

## Project Info

- **Name:** {project_name}
- **Canvas:** {canvas_width}×{canvas_height} @ {fps} fps
- **Duration:** {duration_frames} frames ({duration_seconds}s)
- **Assets:** {asset_count} media files
- **Tracks:** {track_count} ({video_tracks} video, {audio_tracks} audio)

---

## Available IPC Methods (41 total)

### Timeline Operations
| Method | Description |
|--------|-------------|
| `timeline.get` | Full timeline state with clip FPS, resolution, speed |
| `timeline.insert_clip` | Place clip on track (needs asset_id, track_id, position) |
| `timeline.remove_clip` | Remove clip by clip_id |
| `timeline.move_clip` | Move clip to new track/position |
| `timeline.trim_clip` | Change source in/out points |
| `timeline.split_clip` | Split at frame (scene detection) |
| `timeline.ripple_delete` | Remove and close gap |
| `timeline.add_track` | Add video/audio/text track |
| `timeline.remove_track` | Remove track |
| `timeline.set_clip_speed` | Set playback speed (1.0=normal, 2.5=2.5× faster) |
| `timeline.set_playhead` | Move playhead to frame |
| `timeline.add_filter` | Add effect filter to clip |

### Gallery (Media Pool)
| Method | Description |
|--------|-------------|
| `gallery.import` | Import media files |
| `gallery.list` | List all assets |
| `gallery.probe` | Get file metadata without importing |
| `gallery.annotate` | Set AI description + labels on asset |
| `gallery.remove` | Remove asset from pool |

### Query & Analysis
| Method | Description |
|--------|-------------|
| `query.search_clips` | Search clips by label/description/annotation |
| `query.find_gaps` | Find empty spaces on a track |
| `query.analyze_pacing` | Get per-clip duration and speed stats |

### Generation
| Method | Description |
|--------|-------------|
| `generate.narration` | TTS narration via Mosslanding (returns asset_id) |

### Project
| Method | Description |
|--------|-------------|
| `project.get` | Full project snapshot |
| `project.save` | Save to file |
| `project.export` | Export to video (H.264, H.265, ProRes, VP9) |
| `undo.undo` / `undo.redo` | Undo/redo operations |

### Semantic Plan (for complex multi-step edits)
| Method | Description |
|--------|-------------|
| `semantic.plan.get` | Load persisted plan |
| `semantic.plan.save` | Save plan (EditPlan with decisions) |
| `semantic.plan.validate` | Check plan for errors before applying |
| `semantic.plan.apply` | Execute plan on timeline |
| `semantic.plan.override` | Accept/reject individual decisions |

---

## Speed Formula

When source FPS ≠ canvas FPS, fix playback speed:
```
correct_speed = source_fps / canvas_fps
```
Example: 60fps clip on 24fps timeline → speed = 60/24 = 2.5

---

## Scene Detection

Use `timeline.split_clip` with `at_frame` from scene detection.
Scene changes can be found with:
```bash
ffmpeg -i video.mp4 -vf "scdet=t=10" -an -f null - 2>&1 | grep lavfi.scd
```

---

## Gap Removal

1. Call `query.find_gaps` with track_id
2. For each gap `[start, end]`:
   - Find all clips after `end`
   - Move them left by `(end - start)` frames via `timeline.move_clip`
3. Or use `timeline.ripple_delete` on the clip before the gap

---

## Similarity Grouping

1. Annotate assets with `gallery.annotate` (description + labels)
2. Use `query.search_clips` with category terms to find related clips
3. Remove and re-insert clips grouped by similarity category

---

## Agent Best Practices

1. **Always validate before applying** — use `semantic.plan.validate` for complex edits
2. **One mutation at a time** — avoid overlapping edits on the same track
3. **Check for gaps after rearranging** — call `query.find_gaps`
4. **Fix FPS mismatches** — 60fps clips on 24fps canvas play 2.5× slow
5. **Verify audio tracks exist** — use `timeline.add_track` with `kind: "audio"`
6. **Use batch.execute for atomicity** — group related edits
7. **Save frequently** — call `project.save` after major changes
8. **Check `source_fps` and `source_width/height` in timeline.get** — know your media
9. **For narration: generate first, then insert** — `generate.narration` returns asset_id
10. **Prefer semantic plans for edits >5 operations** — cleaner, undoable, validatable

---

## Example: Fix All Frame Rate Issues

```python
# 1. Get timeline
tl = call("timeline.get")
clips = tl["result"]["snapshot"]["tracks"][0]["clips"]

# 2. Fix each mismatched clip
for clip in clips:
    if clip["source_fps"] != 24 and clip["source_fps"] > 0:
        correct_speed = clip["source_fps"] / 24
        call("timeline.set_clip_speed", {
            "clip_id": clip["clip_id"],
            "speed": correct_speed
        })
```

## Example: Generate and Place Narration

```python
# 1. Generate narration
narration = call("generate.narration", {
    "text": "Welcome to my video about...",
    "language": "English",
    "quality": 16
})

# 2. Ensure audio track exists
tl = call("timeline.get")
audio_track = next((t for t in tl["result"]["snapshot"]["tracks"]
                    if t.get("kind") == "Audio"), None)
if not audio_track:
    audio_track = call("timeline.add_track", {"kind": "audio", "name": "Narration"})

# 3. Place narration
call("timeline.insert_clip", {
    "asset_id": narration["result"]["asset_id"],
    "track_id": audio_track["result"]["track_id"],
    "position": 0,
    "source_in": 0,
    "source_out": narration["result"]["duration_frames"]
})
```

---

## Project-Specific Notes

{project_notes}

---

*Generated by Rook Agent Framework · 2026-06-12*
