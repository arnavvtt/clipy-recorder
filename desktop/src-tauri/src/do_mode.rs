//! Do mode: one tap of the Do key, and Clipy listens for one task after the
//! other. A task starts when the person pauses; once it is done, Clipy
//! listens again. It ends with another tap, Esc, a while without a word, or a
//! task that did not simply get done (its card stays on screen to be read).
//!
//! The microphone is closed while a task runs. The key loop in `talk.rs`
//! drives this; the capture threads feed [`Ear`].

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

/// A pause this long ends a task. People stop for less between words.
const END_PAUSE: usize = RATE * 7 / 10;
/// Without a word for this long, Do mode is over.
const NOBODY_TALKS: Duration = Duration::from_secs(15);
/// When no pause can be made out, a task starts after this long.
const LONGEST: Duration = Duration::from_secs(60);

const RATE: usize = crate::dictation::PCM_RATE as usize;
const LOOK_EVERY: usize = RATE / 10;
/// How far back a look goes. What was said before is known already.
const LOOK_BACK: usize = RATE * 20;

static ON: AtomicBool = AtomicBool::new(false);
/// A task was handed over and has not ended.
static BUSY: AtomicBool = AtomicBool::new(false);
/// Do mode was just turned on: its first take has not begun.
static FIRST: AtomicBool = AtomicBool::new(false);
/// Takes in a row that had no words in them.
static EMPTY: AtomicU8 = AtomicU8::new(0);
/// Esc was pressed after the words were said and before their task began.
static DROPPED: AtomicBool = AtomicBool::new(false);
/// The take that is starting is for a task.
static FOR_A_TASK: AtomicBool = AtomicBool::new(false);
static HEARD: AtomicU8 = AtomicU8::new(NOTHING);

const NOTHING: u8 = 0;
const TALKING: u8 = 1;
const PAUSED: u8 = 2;

pub(crate) fn on() -> bool {
    ON.load(Ordering::SeqCst)
}

pub(crate) fn turn_on() {
    if !ON.swap(true, Ordering::SeqCst) {
        FIRST.store(true, Ordering::SeqCst);
        EMPTY.store(0, Ordering::SeqCst);
        tracing::info!("Do mode on");
    }
}

pub(crate) fn off() {
    if ON.swap(false, Ordering::SeqCst) {
        tracing::info!("Do mode off");
    }
}

/// Esc while the words become text: they are not done, and Do mode is over.
pub(crate) fn drop_words() {
    if !DROPPED.swap(true, Ordering::SeqCst) {
        tracing::info!("Do: the words were dropped with Esc");
    }
    off();
}

pub(crate) fn words_dropped() -> bool {
    DROPPED.load(Ordering::SeqCst)
}

/// The words of a take became a task.
pub(crate) fn task_begins() {
    EMPTY.store(0, Ordering::SeqCst);
    BUSY.store(true, Ordering::SeqCst);
}

/// A take had a sound and no words. A cough is fine once; a noise that goes
/// on must not keep the microphone open.
pub(crate) fn heard_no_words() {
    if EMPTY.fetch_add(1, Ordering::SeqCst) >= 1 {
        off();
    }
}

/// It is over. Anything but done is for the person to read first.
pub(crate) fn task_over(done: bool) {
    if !done {
        off();
    }
    BUSY.store(false, Ordering::SeqCst);
}

/// Time to open the microphone again, if no take is on.
pub(crate) fn may_listen() -> bool {
    on() && !BUSY.load(Ordering::SeqCst)
}

/// Called before the microphone opens. True when the start sound plays: not
/// for the takes that Do mode begins by itself.
pub(crate) fn take_begins(for_a_task: bool) -> bool {
    FOR_A_TASK.store(for_a_task, Ordering::SeqCst);
    HEARD.store(NOTHING, Ordering::SeqCst);
    DROPPED.store(false, Ordering::SeqCst);
    !for_a_task || !on() || FIRST.swap(false, Ordering::SeqCst)
}

/// Nothing was said in this take so far.
pub(crate) fn nothing_said() -> bool {
    HEARD.load(Ordering::SeqCst) == NOTHING
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// The task was said: end the take and do it.
    Run,
    /// Nobody talks: end the take and Do mode.
    Quiet,
}

/// What a hands-free take for a task does next, `elapsed` after it began.
pub(crate) fn step(elapsed: Duration) -> Option<Step> {
    next(HEARD.load(Ordering::SeqCst), elapsed)
}

fn next(heard: u8, elapsed: Duration) -> Option<Step> {
    match heard {
        PAUSED => Some(Step::Run),
        NOTHING if elapsed >= NOBODY_TALKS => Some(Step::Quiet),
        _ if elapsed >= LONGEST => Some(Step::Run),
        _ => None,
    }
}

/// Hears in the microphone's audio when a task has been said.
#[derive(Default)]
pub(crate) struct Ear {
    looked: usize,
}

impl Ear {
    /// Called with the whole take so far, 16 kHz mono; cheap between looks.
    pub(crate) fn offer(&mut self, pcm: &[f32]) {
        if pcm.len() < self.looked + LOOK_EVERY || !FOR_A_TASK.load(Ordering::SeqCst) {
            return;
        }
        self.looked = pcm.len();
        let before = HEARD.load(Ordering::SeqCst);
        let now = judge(before, &pcm[pcm.len().saturating_sub(LOOK_BACK)..]);
        if now != before {
            HEARD.store(now, Ordering::SeqCst);
        }
    }
}

fn judge(before: u8, recent: &[f32]) -> u8 {
    match crate::dictation::speech_end(recent) {
        // Speech from before what is looked at, or a room too loud to tell.
        None => before,
        Some(end) if recent.len() - end >= END_PAUSE => PAUSED,
        Some(_) => TALKING,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(spans: &[(f64, f32)], room: f32) -> Vec<f32> {
        let mut pcm = Vec::new();
        for &(sec, loud) in spans {
            let from = pcm.len();
            let n = (sec * RATE as f64) as usize;
            pcm.extend((from..from + n).map(|i| {
                (i as f32 * 0.07).sin() * loud + (i as f32 * 0.9).sin() * room
            }));
        }
        pcm
    }

    /// What is known after each tenth of a second.
    fn hear(pcm: &[f32]) -> Vec<u8> {
        let mut heard = NOTHING;
        (LOOK_EVERY..=pcm.len())
            .step_by(LOOK_EVERY)
            .map(|end| {
                heard = judge(heard, &pcm[end.saturating_sub(LOOK_BACK)..end]);
                heard
            })
            .collect()
    }

    #[test]
    fn a_task_ends_at_a_pause_and_not_between_words() {
        for room in [0.0, 0.02, 0.08, 0.2] {
            let said = audio(&[(1.0, 0.0), (0.8, 0.5), (0.4, 0.0), (0.9, 0.5), (1.0, 0.0)], room);
            let heard = hear(&said);
            let first = |what| heard.iter().position(|h| *h == what).map(|i| (i + 1) * 100);
            assert!((1000..=1300).contains(&first(TALKING).unwrap()), "{room} {heard:?}");
            assert!((3700..=4000).contains(&first(PAUSED).unwrap()), "{room} {heard:?}");
        }
    }

    #[test]
    fn silence_and_a_steady_noise_are_not_a_task() {
        assert!(hear(&audio(&[(3.0, 0.0)], 0.0)).iter().all(|h| *h == NOTHING));
        assert!(hear(&audio(&[(3.0, 0.0)], 0.2)).iter().all(|h| *h == NOTHING));
    }

    /// A hiss, as from a fan, and not a tone.
    fn hiss(pcm: &mut [f32], loud: f32) {
        let mut x = 1u32;
        for s in pcm {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *s += (x as f32 / u32::MAX as f32 - 0.5) * 2.0 * loud;
        }
    }

    #[test]
    fn a_loud_fan_does_not_hide_the_voice_and_is_not_one() {
        let mut said = audio(&[(1.0, 0.0), (0.8, 0.4), (0.4, 0.0), (0.9, 0.4), (1.0, 0.0)], 0.0);
        hiss(&mut said, 0.25);
        let heard = hear(&said);
        let first = |what| heard.iter().position(|h| *h == what).map(|i| (i + 1) * 100);
        assert!((1000..=1300).contains(&first(TALKING).unwrap()), "{heard:?}");
        assert!((3700..=4100).contains(&first(PAUSED).unwrap()), "{heard:?}");
        let mut fan = vec![0.0; RATE * 16];
        hiss(&mut fan, 0.25);
        assert!(hear(&fan).iter().all(|h| *h == NOTHING));
    }

    #[test]
    fn it_gives_up_on_silence_and_on_a_room_without_pauses() {
        let sec = Duration::from_secs;
        assert_eq!(next(PAUSED, sec(1)), Some(Step::Run));
        assert_eq!(next(NOTHING, sec(14)), None);
        assert_eq!(next(NOTHING, sec(15)), Some(Step::Quiet));
        assert_eq!(next(TALKING, sec(59)), None);
        assert_eq!(next(TALKING, sec(60)), Some(Step::Run));
    }

    #[test]
    fn it_listens_again_only_after_a_task_that_got_done() {
        turn_on();
        assert!(take_begins(true), "the start sound");
        task_begins();
        assert!(!may_listen());
        task_over(true);
        assert!(may_listen());
        assert!(!take_begins(true));
        // Esc before the words became a task.
        drop_words();
        assert!(words_dropped() && !on());
        turn_on();
        take_begins(true);
        assert!(!words_dropped());
        // A cough, and then a noise that goes on.
        heard_no_words();
        assert!(on());
        task_begins();
        task_over(true);
        heard_no_words();
        assert!(on());
        heard_no_words();
        assert!(!on());
        turn_on();
        task_begins();
        task_over(false);
        assert!(!on() && !may_listen());
    }
}
