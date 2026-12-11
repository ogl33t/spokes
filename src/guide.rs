//! The text behind the `guide` tool: every state a node can be in, in one short page.
//! The connect-time instructions stay a few lines and point here ("call guide if unsure").

pub const GUIDE: &str = "\
SPOKES GUIDE: what every field and state means

THREE QUESTIONS, THREE FIELDS (they are independent; changing one never changes another)
  status      Is it finished?                 open, in_progress, waiting, done, dropped
  refinement  Can an agent start it yet?      idea, brainstormed, understood, planned, ready
  type        What kind of work is it?        bug, feature, chore, idea, epic, spike
refinement and type are optional labels. Leave them unset unless the user gave one or you know it.

STATUS (what happened to the work)
  open         nobody holds it; it can show up in next.
  in_progress  an agent claimed it (claim). Set by claim, not by hand.
  waiting      an agent asked the user a question (ask). Set by ask; answer reopens it.
  done         finished. set_status done. A repeating task comes back with its next due date.
  dropped      won't do. set_status dropped. There is no delete.
  Areas (kind area) never finish: they can be dropped but never done.
  Nothing closes over unfinished work. done and dropped are refused while anything under the node, at
  any depth, is unfinished: pass those ids in the same set_status call, or finish, drop or move them
  first. Close only what is really finished or unwanted: closing ends another agent's claim, so check
  the ones the refusal says are held. Reopening is refused under a done or dropped node unless that one
  is reopened in the same call.

REFINEMENT (how ready the work is to pick up; it stops at ready)
  idea          a rough thought; nothing is decided.
  brainstormed  options were explored; no choice yet.
  understood    what is wanted is clear and played back to the user.
  planned       a plan exists: ordered steps with a done-when for each.
  ready         an agent can claim it now and start.
  Once work starts, status carries it (claim -> in_progress -> done). Do not put started work back in refinement.
  Done and dropped nodes show none and match no refinement filter; the stored value returns on reopen.

TYPE (what kind of work)
  bug       something is broken.   feature  something new.   chore  upkeep, no behaviour change.
  idea      a thought to keep.     epic     a big goal; its children are the parts.
  spike     research that ends in a written answer in notes. Spikes under one parent are independent,
            so they can run in parallel. Finish one by notes_append of the findings, then set_status done;
            if it implies work, add that work as new nodes.

TRACKED (what the user follows)
  The user follows some nodes, usually an epic, and spokes-view lists the tracked ones with their progress.
  update tracked: true when the user asks to track a node; tracked: false stops it. search tracked: true
  lists them. It changes nothing about status, priority, focus or next.

STRUCTURE
  Everything is one tree; each node has one parent. A parent with ordered: true holds steps and only the
  first unfinished step is actionable (marked <- next). A project is simply a task with children.
  Position always means something. Ordered parent: it is the sequence. Unordered parent: it ranks the
  siblings within a priority level, so next lists same-level work in tree order (the order get shows).
  To rank a task higher, move it up (move before a sibling); priority still comes first.

HOW AN AGENT WORKS A TASK
  next -> claim (use one agent label all session) -> do it, notes_append as you go -> set_status done.
  Stuck or need a decision: ask (it waits for the user), do not guess. Giving up: release with a note.
  Adding: search first, then add with 2 to 5 aliases; pass the user's own words in source. A second
  unfinished node with the same title under one parent is refused (case, accents, punctuation and
  spacing ignored; done and dropped siblings do not count), on add, move and a rename with update.
  add's reply names likely duplicates anywhere in the tree (\"Possible duplicates of ...\"): if one is
  the same work, use it and drop the new node. To insert a step, pass before or after a sibling id
  on add (parent can then be left out); without either the node goes last. To add several nodes
  under an existing node (a plan for a task that exists), pass parent and children with no title.

BATCH (several calls in one)
  Two or more actions: make one batch call. steps is a list of {\"tool\": name, \"args\": {...}}, args being
  what that tool takes alone; agent on the batch covers every step that takes one. Steps run in order and
  each stands alone: one failing does not stop the rest or undo what ran, so read each line of the reply.
  \"$N\" in an id argument (id, ids, parent, before, after, scope) is the node step N added; if step N
  added none, the step using it is skipped. A read step gets its whole reply, a write one line. Use
  separate calls when you must see a result before choosing the next action. At most 50 steps.

FINDING LEFTOVER WORK
  next is a queue: it hides what sits under a held or waiting parent. search lists all of it. Leave
  query out and pass state: stalled (a claim ran out), claimed (a live claim), in_progress (both),
  waiting (on the user), open (nobody holds it), children_done (nothing open beneath, a subtask
  done, the task itself unfinished) or under_closed (unfinished under a done or dropped task, which
  only older data can have: move it, close it or reopen what is above). claimed_by lists what one
  agent label holds; untouched_days the tasks idle that long. scope narrows it, filters combine, and each line names the holder and the
  expiry. When you finish work, search for other open nodes it covers and close them or note them.

HINTS
  A reply may end with a line starting \"Next: \". It is a hint from the node's current state: the next
  step of an ordered parent, or that all steps are done so the parent can be closed; on get, next and
  notes_append, a reminder to claim an open task nobody holds before working on it (claim sets
  in_progress; there is no set_status in_progress); on claim of a task with open children, their ids,
  so you claim the subtask you are working on too, or the user's own words to read; on a refused claim,
  where to find other work. After other writes: on add, the first step of a plan, a node placed ahead of the next step, a task left under the
  root, tasks without aliases and a missing agent label; on release with nothing written down, a hand-off note to add; on ask
  and answer, the call that comes next; on move, a changed next step or a parent left finished; on
  a search by state, how to take over a stalled task or close a finished parent. It appears
  only when the state calls for it. Follow it unless you know better; it never repeats what you just
  did.

SEARCHING
  Several keywords at once, as alternatives. A typed id (958, #958, SPOKE-958) puts that node first,
  even if it is done or dropped. Nodes matching more of the rarer words rank first; by default
  (match: \"best\") much weaker matches are left out and counted. match: \"any\" lists every node with
  any keyword, match: \"all\" only nodes with every keyword. \"(matched 2 of 3: a, b)\" says which words a
  partial match had. \"+N more ... Pass offset: 10\" gives the next page. Paths (in search
  and get) show the last 3 ancestors with ids (\"… / Spokes (SPOKE-5) / agent-feedback (SPOKE-182)\");
  full_paths: true shows all.

READING A LINE
  +notes has a body (get notes: true). +source has the user's original words. (2/5) means two of five
  children are done. p1..p4 is priority; children inherit it. \"tracked\" means the user follows it.";

#[cfg(test)]
mod tests {
    use super::GUIDE;
    use crate::model::{Refinement, WorkType};

    #[test]
    fn explains_hints() {
        assert!(GUIDE.contains("HINTS"));
        assert!(GUIDE.contains(crate::hints::PREFIX.trim_end()));
    }

    #[test]
    fn explains_batch() {
        assert!(GUIDE.contains("BATCH"));
        assert!(GUIDE.contains("$N"));
    }

    /// The guide must name every refinement, type and status the server accepts, so a new
    /// value cannot ship without being explained.
    #[test]
    fn names_every_value_the_server_accepts() {
        for r in Refinement::ALL {
            assert!(GUIDE.contains(r.as_str()), "guide misses refinement {r}");
        }
        for t in WorkType::ALL {
            assert!(GUIDE.contains(t.as_str()), "guide misses type {t}");
        }
        for s in ["open", "in_progress", "waiting", "done", "dropped"] {
            assert!(GUIDE.contains(s), "guide misses status {s}");
        }
    }
}
