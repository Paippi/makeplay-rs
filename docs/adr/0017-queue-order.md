# 0017. What the watch mode does first

- **Status:** Accepted
- **Date:** 2027-01-01

## Context

The watch mode worked through each batch (startup, rescans, settled changes) in path
order, and handled nothing else until the batch was done. After a change that redoes
much of the library (new settings, a fix), a batch takes days. When an output that was
watchable is deleted during one (e.g. to redo two episodes after a missing font was
installed), the episodes are missing from the player until the whole batch is done and
the next rescan finds them. A new episode also waits behind every changed video.

## Decision

**A queue with a dispatcher.** The watcher puts videos into a queue; a dispatcher takes
them from its front as conversion slots free up. The watcher stays free to react while
a batch runs. A video already queued isn't added twice.

**Batches in order of need**, judged from the records alone (no probing):

1. videos whose output is gone (recorded as made, file missing): something you could
   watch no longer is;
2. new videos, and others never done for a profile;
3. changed videos: their old output still plays meanwhile;
4. the rest (up to date, failed before), which are only checked.

Path order within each group, so a season comes out episode by episode.

**Deleted outputs jump the queue.** The output folders are watched too. When a video
file in one is removed and the library still has a video with the same name (any video
extension) in the matching folder, that video goes to the front of the queue. Files
makeplay removes itself are either hidden (partial files), belong to videos that are
gone (prune), or are old-extension outputs being replaced; none of these leads to extra
work beyond a quick check.

**`makeplay prioritize <videos or folders>`** puts videos at the front by hand. It
appends their paths to `prioritize` next to the configuration; the watch takes the file
within a second (renaming it first, so lines appended meanwhile aren't lost) and keeps
the videos in `prioritized` until each one's run has finished: its output uploaded and
recorded, or failed. Not when a worker gets the job, since a worker can stop or its
machine go offline mid-job. At startup, `prioritized` goes to the front of the queue
before anything else, so a restart keeps the order. A file rather than an HTTP call: it works without a `[coordinator]`
and needs no token, and only someone who can write the configuration's folder can use
it.

## Consequences

- `makeplay status` shows the queue's first videos that need work ("next up"), asked
  from the coordinator; without a `[coordinator]` there's nobody to ask.
  `makeplay status --todo` lists everything to do in the queue's order (the coordinator
  sends all of it), or without a coordinator in the order the watch mode would use.
- Progress prefixes (`[i/n]`) count since the queue last ran empty, not per batch.
- `makeplay run` keeps its order (the files given, or path order).
- Output folders are watched recursively; on inotify this needs a watch per folder, as
  the library does.
- Priority is per video, not per job: a video put first still waits for a free slot,
  and a long conversion already running isn't interrupted.
