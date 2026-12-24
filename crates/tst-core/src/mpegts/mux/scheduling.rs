//! PSI + PCR scheduling for `Muxer`: one delivery clock per program.
//!
//! A program's clock is the base of its last PCR. A push on the PCR PID
//! moves it to the push's decode time minus `pcr_lead_ms`, and backward only
//! as a signalled new time base, so the PCR a receiver reads is behind the
//! decode time of the access unit that follows it. Pushes on the other PIDs
//! move it only when the PCR stream is not pushing. `Muxer::plan_clock` works out what one push does to the
//! clock without touching state; `reserve_preamble` checks the result against
//! the buffer and only then commits it, so a refused push changes nothing.
//!
//! PSI rides the same clock: a set is one PAT + one PMT per live program,
//! sent by a push whose program's clock has advanced `psi_interval_ms` since
//! that program's anchor. The pusher's anchor becomes its clock; every other
//! program takes its own clock as its anchor at its next push, so no
//! program's clock is ever compared with another's.

use super::Muxer;
use super::psi::{PmtStreamEntry, write_pat_packet, write_pmt_packet};
use super::slot::{PcrStream, PsiAnchor};
use super::state::pmt_stream_type_byte;
use super::ts::{AdaptationField, write_pcr_only_packet};
use crate::error::MuxError;
use crate::mpegts::common::{Pcr27mhz, Pts90khz, pts_diff_33bit};
use alloc::vec::Vec;

/// One second, the longest an H.222.0 decoder buffer holds an access unit,
/// so the longest two timestamps of one timeline can be apart for reasons
/// of reordering or buffering. A push on the PCR PID further behind the
/// clock than this starts a new time base; another PID that has run on for
/// longer than this with no push on the PCR PID takes the clock.
pub(super) const TIMELINE_RESTART_90KHZ: i64 = 90_000;

const MASK_33: u64 = (1 << 33) - 1;

/// What the program clock decided for the push that was just reserved.
pub(super) struct ClockPlan {
    /// PCR for the push's first TS packet; `None` when that packet carries
    /// none.
    pub(super) pcr: Option<Pcr27mhz>,
    /// The first packet opens a new time base.
    pub(super) discontinuity: bool,
    /// The program clock after this push: 33-bit, 90 kHz.
    clock: u64,
}

impl ClockPlan {
    /// Adaptation field for the push's first TS packet.
    pub(super) fn first_af(&self, random_access: bool) -> AdaptationField {
        AdaptationField {
            random_access,
            pcr: self.pcr,
            discontinuity: self.discontinuity,
            es_priority: false,
        }
    }
}

/// The effect of one push (or tick) on a program's clock, not yet applied.
struct ClockStep {
    /// The program clock after the push.
    clock: u64,
    psi: bool,
    /// No set goes out; the program takes `clock` as its PSI anchor.
    psi_anchor: bool,
    /// The clock a restart leaves, when a PCR-only packet must repeat it
    /// before the new time base opens.
    repeat: Option<u64>,
    /// A PCR-only packet goes out on the PCR PID before the payload.
    pcr_only: bool,
    /// The push's first packet carries the PCR.
    first_pcr: bool,
    /// The PCR of this push opens a new time base.
    restart: bool,
    /// What the push tells about the PCR stream.
    pcr_stream: PcrStreamStep,
}

/// What one push changes in what is known about the PCR stream.
#[derive(Clone, Copy)]
enum PcrStreamStep {
    Unchanged,
    /// A push on the PCR PID (or a tick): it is pushing.
    Pushed,
    /// A push on another PID whose decode time becomes that PID's entry in
    /// `ProgramSlot::since_pcr_push`.
    Mark(u16, u64),
    /// Another PID ran a second past its entry: the PCR stream has stopped.
    Stopped,
}

impl Muxer {
    /// Work out what a push with decode time `decode_ts` on `pid` does to
    /// program `prog_idx`'s clock. `pid` is `None` for a tick,
    /// which stands in for a push on the PCR PID. `force_pcr` asks for a PCR
    /// on the first packet even when none is due (a key frame).
    #[inline(always)]
    fn plan_clock(
        &self,
        prog_idx: usize,
        decode_ts: Pts90khz,
        pid: Option<u16>,
        force_pcr: bool,
    ) -> ClockStep {
        let slot = &self.slots[prog_idx];
        let tick = pid.is_none();
        let on_pcr = pid.is_none_or(|p| p == slot.pcr_pid);
        let decode = decode_ts.masked_33bit();

        // While the PCR stream is pushing, another PID's timestamps do not
        // move the clock: metadata stamped at capture can run ahead of
        // encoder-delayed video, and a PCR taken from it would pass the
        // video's decode time. One timestamp cannot show that the PCR
        // stream has stopped (it may be a stray, or a steady offset), so
        // the evidence is a PID's own progress: more than a second of it
        // since the last push on the PCR PID.
        let (live, pcr_stream) = match (pid, slot.pcr_stream) {
            (Some(pid), PcrStream::Pushed) if !on_pcr => {
                match slot.since_pcr_push.iter().find(|(p, _)| *p == pid) {
                    None => (true, PcrStreamStep::Mark(pid, decode)),
                    Some(&(_, lowest)) => {
                        let progress = pts_diff_33bit(decode, lowest);
                        if progress > TIMELINE_RESTART_90KHZ {
                            // From here every PID may move the clock, until
                            // the PCR stream pushes again.
                            (false, PcrStreamStep::Stopped)
                        } else if progress < 0 {
                            (true, PcrStreamStep::Mark(pid, decode))
                        } else {
                            (true, PcrStreamStep::Unchanged)
                        }
                    }
                }
            }
            _ if on_pcr => (false, PcrStreamStep::Pushed),
            _ => (false, PcrStreamStep::Unchanged),
        };

        let candidate = (decode + (1 << 33) - self.pcr_lead_90khz) & MASK_33;
        let (new_clock, pcr_due, restart) = match slot.clock {
            Some(clock) if live => (clock, false, false),
            Some(clock) => {
                let advance = pts_diff_33bit(candidate, clock);
                if advance >= 0 {
                    (candidate, advance >= self.pcr_interval_90khz, false)
                } else if on_pcr && advance < -TIMELINE_RESTART_90KHZ {
                    // Too far behind to be reordering: the PCR stream is on
                    // a new timeline, and no timestamp of it may precede its
                    // first PCR (H.222.0 §2.4.3.5), so it opens here.
                    (candidate, true, true)
                } else {
                    // Never backward: a candidate behind the clock holds it.
                    (clock, false, false)
                }
            }
            None => (candidate, true, false),
        };
        let (psi, psi_anchor) = match slot.psi_last {
            _ if restart => (true, false),
            PsiAnchor::Due => (true, false),
            PsiAnchor::SetSeen => (false, true),
            PsiAnchor::At(last) => (
                pts_diff_33bit(new_clock, last) >= self.psi_interval_90khz,
                false,
            ),
        };
        ClockStep {
            clock: new_clock,
            psi,
            psi_anchor,
            // Every time base gets the two PCRs that H.222.0 §2.7.2 asks for
            // between discontinuities, the first one included. A clock that
            // is set has had one.
            repeat: slot.clock.filter(|_| restart && slot.pcrs_on_time_base < 2),
            pcr_only: pcr_due && (tick || (!on_pcr && !live)),
            first_pcr: on_pcr && !tick && (pcr_due || force_pcr),
            restart,
            pcr_stream,
        }
    }

    /// `BufferFull` unless the PSI and PCR-only packets of `step` plus
    /// `payload_pkts` fit in the queue.
    fn reserve(&self, step: &ClockStep, payload_pkts: usize) -> Result<(), MuxError> {
        // 1 PAT + one PMT per live program, as `emit_psi` writes.
        let psi_packets = if step.psi {
            1 + self.live_slots().count()
        } else {
            0
        };
        let pcr_packets = usize::from(step.repeat.is_some()) + usize::from(step.pcr_only);
        if self.queue.len() + psi_packets + pcr_packets + payload_pkts > self.config.buffer_packets
        {
            return Err(MuxError::BufferFull {
                capacity_packets: self.config.buffer_packets as u64,
            });
        }
        Ok(())
    }

    /// Advance the program clock for one push: check buffer headroom, then
    /// queue the PSI and PCR-only packets that are due.
    ///
    /// `decode_ts` is the push's decode time (DTS when the push has one,
    /// else PTS), `pid` the elementary-stream PID being pushed,
    /// `payload_pkts` the TS-packet count of the PES (from `ts_packets_for`),
    /// and `force_pcr` asks for a PCR on the first packet even when none is
    /// due. Returns what that first packet must carry. On `BufferFull`
    /// nothing has changed.
    pub(super) fn reserve_preamble(
        &mut self,
        prog_idx: usize,
        decode_ts: Pts90khz,
        pid: u16,
        payload_pkts: usize,
        force_pcr: bool,
    ) -> Result<ClockPlan, MuxError> {
        let step = self.plan_clock(prog_idx, decode_ts, Some(pid), force_pcr);
        self.reserve(&step, payload_pkts)?;
        Ok(self.commit_clock(prog_idx, &step))
    }

    /// Advance program `program_number`'s clock to `now` without pushing
    /// anything: queue the PSI and the PCR-only packet that are due.
    ///
    /// A push writes a PCR only on its own first packet, so the gap between
    /// two PCRs is the first whole number of push intervals that reaches
    /// [`MuxerConfig::pcr_interval_ms`]. A program whose PCR PID carries
    /// fewer than ten access units a second cannot meet the 100 ms PCR
    /// interval of H.222.0 §2.7.2 that way, and neither can a faster one
    /// with `pcr_interval_ms` above 50 at an unlucky frame rate (100 at
    /// 24 fps gives 125 ms). Such a source calls `tick` between pushes, at
    /// least every `pcr_interval_ms` of stream time. It also keeps PSI
    /// repeating while nothing is pushed.
    ///
    /// `now` is a time on the PCR stream's decode timeline: the decode time
    /// an access unit pushed at this moment would have. The PCR written is
    /// `now` minus [`MuxerConfig::pcr_lead_ms`]. A tick counts as activity
    /// on the PCR stream: while ticks arrive, pushes on the program's other
    /// PIDs do not move the clock, and a `now` whose PCR would fall more than
    /// a second behind the clock starts a new time base, as such a push
    /// would: when the time base it ends has had a single PCR, that PCR is
    /// queued once more first, in a PCR-only packet of its own. A tick that
    /// finds nothing due queues nothing.
    ///
    /// # Errors
    /// - [`MuxError::ProgramNotFound`] if no live program has that number.
    /// - [`MuxError::BufferFull`] if the packets do not fit; nothing changed.
    ///
    /// [`MuxerConfig::pcr_interval_ms`]: super::MuxerConfig::pcr_interval_ms
    /// [`MuxerConfig::pcr_lead_ms`]: super::MuxerConfig::pcr_lead_ms
    pub fn tick(&mut self, program_number: u16, now: Pts90khz) -> Result<(), MuxError> {
        let prog_idx = self
            .slots
            .iter()
            .position(|s| s.program_number() == Some(program_number))
            .ok_or(MuxError::ProgramNotFound { program_number })?;
        let step = self.plan_clock(prog_idx, now, None, false);
        self.reserve(&step, 0)?;
        self.commit_clock(prog_idx, &step);
        Ok(())
    }

    /// Apply `step`: queue its PSI and PCR-only packets and move the clock.
    #[inline(always)]
    fn commit_clock(&mut self, prog_idx: usize, step: &ClockStep) -> ClockPlan {
        if step.psi {
            self.emit_psi(prog_idx, step.clock);
        } else if step.psi_anchor {
            self.slots[prog_idx].psi_last = PsiAnchor::At(step.clock);
        }
        if let Some(old_clock) = step.repeat {
            self.queue_pcr_only(prog_idx, Pcr27mhz::new(old_clock * 300), false);
        }
        let pcr = Pcr27mhz::new(step.clock * 300);
        if step.pcr_only {
            // Keeps the PCR PID within `pcr_interval_ms` when its own stream
            // is not pushing (KLV-only traffic on a video-PCR program).
            self.queue_pcr_only(prog_idx, pcr, step.restart);
        }
        let slot = &mut self.slots[prog_idx];
        if step.restart {
            slot.pcrs_on_time_base = 0;
        }
        if step.pcr_only || step.first_pcr {
            slot.clock = Some(step.clock);
            slot.pcrs_on_time_base = slot.pcrs_on_time_base.saturating_add(1);
        }
        match step.pcr_stream {
            PcrStreamStep::Unchanged => {}
            PcrStreamStep::Pushed => {
                slot.pcr_stream = PcrStream::Pushed;
                slot.since_pcr_push.clear();
            }
            PcrStreamStep::Mark(pid, decode) => {
                match slot.since_pcr_push.iter_mut().find(|(p, _)| *p == pid) {
                    Some(entry) => entry.1 = decode,
                    None => slot.since_pcr_push.push((pid, decode)),
                }
            }
            PcrStreamStep::Stopped => {
                slot.pcr_stream = PcrStream::Silent;
                slot.since_pcr_push.clear();
            }
        }
        ClockPlan {
            pcr: step.first_pcr.then_some(pcr),
            discontinuity: step.restart && step.first_pcr,
            clock: step.clock,
        }
    }

    /// Queue a packet on program `prog_idx`'s PCR PID that carries `pcr` and
    /// no payload.
    fn queue_pcr_only(&mut self, prog_idx: usize, pcr: Pcr27mhz, discontinuity: bool) {
        let mut pkt = [0u8; 188];
        write_pcr_only_packet(
            &mut pkt,
            self.slots[prog_idx].pcr_pid,
            pcr,
            discontinuity,
            &self.counters,
        );
        self.queue.push_back(pkt);
    }

    /// Count a push whose PES carries `pts` on a PID other than the PCR PID
    /// when the program clock has already passed that PTS: the unit reaches
    /// a receiver after the time it was meant for. It is muxed all the same.
    pub(super) fn count_if_late(
        &mut self,
        prog_idx: usize,
        pid: u16,
        pts: Pts90khz,
        plan: &ClockPlan,
    ) {
        if self.slots[prog_idx].pcr_pid != pid && pts_diff_33bit(pts.masked_33bit(), plan.clock) < 0
        {
            self.late_metadata_pushes += 1;
        }
    }

    /// Queue one PAT and one PMT per live program; program `prog_idx`, whose
    /// push sent them, takes `clock` as its anchor, and every other program
    /// takes its own clock at its next push.
    fn emit_psi(&mut self, prog_idx: usize, clock: u64) {
        // Emit one PAT that lists all live programs, then one PMT per live
        // program.
        // The PAT is emitted on every PSI tick regardless of which program
        // triggered the tick, so all programs' state is always visible to
        // receivers after a single PSI interval.
        let mut pat = [0u8; 188];
        let pat_entries = self.pat_entries();
        write_pat_packet(
            &mut pat,
            &pat_entries,
            self.config.transport_stream_id,
            self.pat_version,
            &mut self.counters,
        );
        self.queue.push_back(pat);

        // One PMT per live program — iterate the full slot set so every live
        // program gets a fresh PMT on the tick (not just the triggering one).
        for slot in &self.slots {
            let Some(prog) = &slot.live else {
                continue;
            };
            let mut entries: Vec<PmtStreamEntry> = Vec::with_capacity(prog.streams.len());
            for (i, spec) in prog.streams.iter().enumerate() {
                let stream_type = pmt_stream_type_byte(spec);
                entries.push(PmtStreamEntry {
                    stream_type,
                    elementary_pid: spec.pid(),
                    descriptors: &slot.pmt_descriptor_cache[i],
                });
            }

            let mut pmt = [0u8; 188];
            write_pmt_packet(
                &mut pmt,
                prog,
                slot.pcr_pid,
                &entries,
                slot.pmt_version,
                &mut self.counters,
            )
            .expect("validated MuxerConfig must produce single-section PMT");
            self.queue.push_back(pmt);
        }

        // Every program's PMT just went out, so no slot may stay due: one
        // left `Due` would re-send the whole set at its next push. The others
        // are not given `clock`, which is on the pusher's timeline, not
        // theirs.
        for (i, slot) in self.slots.iter_mut().enumerate() {
            slot.psi_last = if i == prog_idx {
                PsiAnchor::At(clock)
            } else {
                PsiAnchor::SetSeen
            };
        }
    }
}
