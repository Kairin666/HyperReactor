import numpy as np
import pytest

from local_audio import (
    BackendInfo,
    BoundedTranscriptQueue,
    ControlEvent,
    LocalAudioWorker,
    QueueFullError,
    SourceInfo,
    TranscriptEvent,
    VoiceBridge,
    VoiceGateMirror,
    VoiceHostMirror,
)
from helpers import (
    ManualClock,
    SR,
    make_event,
    make_worker,
    silence,
    tone,
    two_turn_audio,
)


def collect(worker, audio, *, chunk_size=1600, clock=None, step_us=0):
    events = []
    results = []
    for start in range(0, len(audio), chunk_size):
        if clock is not None and step_us:
            clock.advance(step_us)
        results.extend(worker.submit_chunk(audio[start : start + chunk_size]))
        events.extend(worker.pipeline.last_events)
    results.extend(worker.finish())
    events.extend(worker.pipeline.last_events)
    return events, results


def test_partial_revisions_final_timestamps_source_and_merged_admission():
    clock = ManualClock(1_000_000)
    worker = make_worker(clock, admission_open=False, max_pending=2)
    audio = np.concatenate([tone(800), silence(600)])
    events, results = collect(worker, audio, clock=clock, step_us=25_000)
    partials = [e for e in events if e.kind == "partial"]
    finals = [e for e in events if e.kind == "final"]
    assert len(partials) >= 2, "the fake ASR revises its text at the 200 ms cadence"
    assert len(finals) == 1
    uid = finals[0].utterance_id
    assert all(e.utterance_id == uid for e in partials + finals)
    assert [e.revision for e in partials] == list(range(1, len(partials) + 1))
    assert len({e.text for e in partials}) == len(partials), "each partial revision changes text"
    assert finals[0].revision == len(partials) + 1
    assert finals[0].is_final and not partials[0].is_final
    assert finals[0].text.startswith("final ") and finals[0].confidence == 0.75
    # timestamps, TTLs, source and backend provenance on every emitted event
    previous_created = 0
    for e in events:
        assert e.created_at_us >= previous_created
        previous_created = e.created_at_us
        assert e.valid_until_us - e.created_at_us == (5_000_000 if e.kind == "partial" else 10_000_000)
        assert e.ttl_us == (5_000_000 if e.kind == "partial" else 10_000_000)
        assert e.audio_end_us > e.audio_start_us
        assert e.audio_start_us >= 0
        assert e.source.kind == "synthetic" and e.source.id == "unit-test-synthetic"
        assert e.source.sample_rate_hz == 16000 and e.source.channels == 1
        assert e.backend.asr == "fake-length-asr" and e.backend.vad == "energy_rms"
        d = e.to_dict()
        assert d["schema"] == "hyperreactor.local_audio.transcript/1"
        assert d["source"]["kind"] == "synthetic" and d["ttl_us"] == e.ttl_us
    assert [e.audio_end_us for e in partials + finals] == sorted(e.audio_end_us for e in partials + finals)
    assert finals[0].audio_end_us > partials[-1].audio_end_us or finals[0].audio_end_us == partials[-1].audio_end_us
    # ack timeline while the simulated voice lane is full: first Queued, revisions Updated, final Finalized
    assert [(r.event_kind, r.ack.kind, r.ack.reason) for r in results] == (
        [("partial", "Queued", "voice_slots")]
        + [("partial", "Updated", None)] * (len(partials) - 1)
        + [("final", "Finalized", None)]
    )
    assert all(r.ack.queue_len == 1 for r in results)
    assert results[-1].ack.text_bytes == len(finals[0].text.encode("utf-8"))
    assert worker.host.dispatched == []
    assert len(worker.host.events_named("voice.query.finalized")) == 1
    assert len(worker.host.events_named("voice.query.updated")) == len(partials) - 1
    # capacity frees -> exactly one round carries the FINAL bounded text and final seq
    worker.host.set_admission(True)
    assert worker.host.try_admit_front(clock()) == ("started", 1)
    assert len(worker.host.dispatched) == 1
    sent = worker.host.dispatched[0]
    assert sent.utterance_id == uid and sent.text == finals[0].text
    assert sent.confidence == finals[0].confidence and sent.at_us == finals[0].created_at_us
    assert sent.seq == results[-1].ack.seq
    # front-end late-revision guard: nothing after the final reaches the host
    late = make_event(
        "partial", utterance_id=uid, revision=len(partials) + 5, text="late",
        created_at_us=clock(), ttl_us=5_000_000,
    )
    before_events = len(worker.host.events)
    res = worker.bridge.handle(late, clock())
    assert res.status == "late_after_final" and res.reason == "utterance_closed"
    assert res.ack is None and len(worker.host.events) == before_events
    assert worker.pipeline.stats()["partial_events"] == len(partials)
    assert worker.pipeline.stats()["final_events"] == 1


def test_event_validity_window_is_enforced_before_gate_and_host():
    clock = ManualClock(1_000_000)
    host = VoiceHostMirror()
    bridge = VoiceBridge(VoiceGateMirror(), host, clock)
    expires = clock() + 1000
    event = make_event("partial", utterance_id=5, revision=1, created_at_us=clock(), valid_until_us=expires)
    clock.now_us = expires - 1
    ok = bridge.handle(event, clock())
    assert ok.status == "submitted" and ok.ack.kind == "Accepted" and bridge._next_seq == 1
    # second utterance with an already-expired event: gate/host/seq untouched
    expired = make_event("final", utterance_id=6, revision=1, created_at_us=clock(), valid_until_us=expires)
    clock.now_us = expires
    seq_before = bridge._next_seq
    events_before = len(host.events)
    res = bridge.handle(expired, clock())
    assert (res.status, res.reason) == ("expired", "stale_event")
    assert res.ack is None and res.indication is None
    assert bridge._next_seq == seq_before and len(host.events) == events_before
    assert host.state.pending_len() == 0 and len(host.dispatched) == 1
    # explicit now_us overrides the clock for the half-open check
    late = bridge.handle(make_event("partial", utterance_id=7, revision=1, created_at_us=0, valid_until_us=10), now_us=10)
    assert (late.status, late.reason) == ("expired", "stale_event")
    # direct host construction guard still allows at_us=0 data timestamp
    assert VoiceGateMirror().query(1, 8, "hi", None, 0).at_us == 0


def test_pending_validity_is_rechecked_at_admission_and_expired_never_dispatches():
    """Reviewer M1 counterexample: final queued at 1.05 s, valid until 1.10 s,
    admission at 5.0 s must be a typed expiry, never a dispatch."""
    clock = ManualClock(1_000_000)
    host = VoiceHostMirror(admission_open=False)
    bridge = VoiceBridge(VoiceGateMirror(), host, clock)
    stale = make_event(
        "final", utterance_id=5, revision=1, text="stale after expiry",
        created_at_us=1_000_000, ttl_us=100_000,
    )
    clock.now_us = 1_050_000
    queued = bridge.handle(stale, clock())
    assert queued.status == "submitted" and queued.ack.kind == "Queued"
    assert host.state.pending_of(5).valid_until_us == 1_100_000
    assert host.state.is_finalized(5)
    host.set_admission(True)
    clock.now_us = 5_000_000
    assert host.try_admit_front(clock()) == ("expired", "stale_event")
    assert host.dispatched == [] and host.pending_ids() == []
    assert host.expired_pending == 1
    rejected = host.events_named("voice.rejected")[-1]
    assert (rejected["utterance_id"], rejected["reason"], rejected["kind"]) == (5, "stale_event", "expired")
    assert host.events_named("voice.query") == []
    # Not polluted: a fresh utterance admitted at the same time starts round 1.
    fresh = make_event(
        "final", utterance_id=6, revision=1, text="fresh after expiry",
        created_at_us=clock(), ttl_us=2_000_000,
    )
    res = bridge.handle(fresh, clock())
    assert res.status == "submitted" and res.ack.kind == "Accepted" and res.ack.round == 1
    assert res.indication.seq == 2, "only the stale queued event consumed seq 1"
    assert len(host.dispatched) == 1
    assert (host.dispatched[0].utterance_id, host.dispatched[0].text) == (6, "fresh after expiry")


@pytest.mark.parametrize(
    ("admit_at", "expected"),
    [(1_099_999, "started"), (1_100_000, "expired")],
)
def test_pending_validity_boundary_is_half_open_at_admission(admit_at, expected):
    clock = ManualClock(1_000_000)
    host = VoiceHostMirror(admission_open=False)
    bridge = VoiceBridge(VoiceGateMirror(), host, clock)
    event = make_event(
        "final", utterance_id=5, revision=1, text="boundary text",
        created_at_us=1_000_000, ttl_us=100_000,
    )
    clock.now_us = 1_050_000
    assert bridge.handle(event, clock()).ack.kind == "Queued"
    assert host.state.pending_of(5).valid_until_us == 1_100_000
    host.set_admission(True)
    result = host.try_admit_front(admit_at)
    if expected == "started":
        assert result == ("started", 1)
        assert [d.text for d in host.dispatched] == ["boundary text"]
        assert host.expired_pending == 0 and host.pending_ids() == []
    else:
        assert result == ("expired", "stale_event")
        assert host.dispatched == []
        assert host.expired_pending == 1 and host.pending_ids() == []
        assert host.events_named("voice.rejected")[-1]["reason"] == "stale_event"


def test_final_update_refreshes_pending_validity_and_allows_later_admission():
    clock = ManualClock(1_000_000)
    host = VoiceHostMirror(admission_open=False)
    bridge = VoiceBridge(VoiceGateMirror(), host, clock)
    partial = make_event(
        "partial", utterance_id=10, revision=1, text="please open",
        created_at_us=1_000_000, ttl_us=100_000,
    )
    clock.now_us = 1_050_000
    assert bridge.handle(partial, clock()).ack.kind == "Queued"
    assert host.state.pending_of(10).valid_until_us == 1_100_000
    final = make_event(
        "final", utterance_id=10, revision=2, text="please open settings",
        created_at_us=1_500_000, ttl_us=5_000_000,
    )
    clock.now_us = 1_500_000
    updated = bridge.handle(final, clock())
    assert updated.status == "submitted" and updated.ack.kind == "Finalized"
    assert host.state.pending_of(10).valid_until_us == 6_500_000
    assert host.state.pending_of(10).text == "please open settings"
    host.set_admission(True)
    clock.now_us = 3_000_000  # after old partial expiry, before refreshed final expiry
    assert host.try_admit_front(clock()) == ("started", 1)
    assert [d.text for d in host.dispatched] == ["please open settings"]
    assert host.expired_pending == 0


def test_try_admit_all_skips_expired_front_and_admits_later_valid_pending():
    clock = ManualClock(1_000_000)
    host = VoiceHostMirror(admission_open=False, max_pending=4)
    bridge = VoiceBridge(VoiceGateMirror(), host, clock)
    clock.now_us = 1_050_000
    stale = make_event(
        "final", utterance_id=20, revision=1, text="stale front",
        created_at_us=1_000_000, ttl_us=100_000,
    )
    assert bridge.handle(stale, clock()).ack.kind == "Queued"
    good = make_event(
        "final", utterance_id=21, revision=1, text="valid second",
        created_at_us=1_050_000, ttl_us=5_000_000,
    )
    assert bridge.handle(good, clock()).ack.kind == "Queued"
    host.set_admission(True)
    attempts = host.try_admit_all(4_000_000)
    assert attempts == [("expired", "stale_event"), ("started", 1)]
    assert [d.utterance_id for d in host.dispatched] == [21]
    assert host.dispatched[0].text == "valid second"
    assert host.pending_ids() == [] and host.expired_pending == 1


def test_new_voice_entry_drops_expired_pending_before_queue_capacity_or_admission():
    clock = ManualClock(1_000_000)
    host = VoiceHostMirror(admission_open=False, max_pending=1)
    bridge = VoiceBridge(VoiceGateMirror(), host, clock)
    clock.now_us = 1_050_000
    stale = make_event(
        "partial", utterance_id=30, revision=1, text="stale fills only slot",
        created_at_us=1_000_000, ttl_us=100_000,
    )
    assert bridge.handle(stale, clock()).ack.kind == "Queued"
    assert host.state.pending_len() == 1
    clock.now_us = 5_000_000
    fresh = make_event(
        "final", utterance_id=31, revision=1, text="fresh uses freed slot",
        created_at_us=clock(), ttl_us=2_000_000,
    )
    res = bridge.handle(fresh, clock())
    assert res.status == "submitted" and res.ack.kind == "Queued"
    assert res.ack.reason == "voice_slots", "expired slot was swept before max_pending check"
    assert host.expired_pending == 1 and host.pending_ids() == [31]
    assert host.dispatched == []
    host.set_admission(True)
    assert host.try_admit_front(clock()) == ("started", 1)
    assert [d.utterance_id for d in host.dispatched] == [31]
    assert host.dispatched[0].text == "fresh uses freed slot"


def test_host_direct_expired_query_is_typed_rejected_without_state_mutation():
    host = VoiceHostMirror(admission_open=False)
    gate = VoiceGateMirror()
    ind = gate.query_final(1, 77, "stale direct", 0.5, 1_000_000)
    ack = host.voice_indication(ind, 1_100_000, valid_until_us=1_100_000)
    assert (ack.kind, ack.reason) == ("Rejected", "stale_event")
    assert host.state.pending_len() == 0 and not host.state.is_known(77)
    assert host.dispatched == []
    assert host.events_named("voice.rejected")[-1]["reason"] == "stale_event"


def test_bridge_guards_revision_and_gate_errors_do_not_reach_host():
    clock = ManualClock(10_000_000)
    host = VoiceHostMirror(admission_open=False)
    bridge = VoiceBridge(VoiceGateMirror(), host, clock)
    e1 = make_event("partial", utterance_id=9, revision=2, text="ok", created_at_us=clock(), ttl_us=10_000_000)
    r1 = bridge.handle(e1, clock())
    assert r1.status == "submitted" and r1.ack.kind == "Queued"
    # same or lower revision is stale at the trusted front end; no seq consumed
    seq_before = bridge._next_seq
    r2 = bridge.handle(make_event("partial", utterance_id=9, revision=2, text="again", created_at_us=clock(), ttl_us=10_000_000), clock())
    assert (r2.status, r2.reason) == ("stale_revision", "non_monotonic_revision")
    assert bridge._next_seq == seq_before and r2.ack is None
    # gate boundaries still apply even for typed events: 1 MiB+ text is typed rejected
    huge = make_event("partial", utterance_id=11, revision=1, text="x" * 1_048_577, created_at_us=clock(), ttl_us=10_000_000)
    r3 = bridge.handle(huge, clock())
    assert (r3.status, r3.reason) == ("gate_rejected", "transcript_too_large")
    assert r3.ack is None and not host.state.is_known(11) and host.state.pending_len() == 1


def test_bounded_queue_coalesces_evicts_prioritizes_finals_and_refuses_full_of_finals():
    queue = BoundedTranscriptQueue(3)
    for uid in range(1, 6):
        outcome = queue.offer(make_event("partial", utterance_id=uid, revision=1, text=f"p{uid}", created_at_us=100, ttl_us=10_000))
        assert len(queue) <= 3
    assert [e.utterance_id for e in queue.items()] == [3, 4, 5]
    assert queue.counters["dropped_oldest_partials"] == 2
    assert queue.offer(make_event("partial", utterance_id=4, revision=2, text="p4new", created_at_us=100, ttl_us=10_000)) == "coalesced_partial"
    assert [e.utterance_id for e in queue.items()] == [3, 4, 5]
    assert queue.items()[1].revision == 2 and queue.items()[1].text == "p4new"
    assert queue.counters["coalesced_partials"] == 1 and len(queue) <= 3
    # finals evict queued partials, never each other
    assert queue.offer(make_event("final", utterance_id=6, revision=2, text="f6", created_at_us=100, ttl_us=10_000)) == "queued_evicting_partial_for_final"
    assert [e.utterance_id for e in queue.items()] == [4, 5, 6]
    assert queue.offer(make_event("final", utterance_id=7, revision=1, text="f7", created_at_us=100, ttl_us=10_000)) == "queued_evicting_partial_for_final"
    assert queue.offer(make_event("final", utterance_id=8, revision=1, text="f8", created_at_us=100, ttl_us=10_000)) == "queued_evicting_partial_for_final"
    assert [e.utterance_id for e in queue.items()] == [6, 7, 8]
    assert queue.counters["evicted_partials_for_final"] == 3
    with pytest.raises(QueueFullError) as err:
        queue.offer(make_event("final", utterance_id=9, revision=1, text="f9", created_at_us=100, ttl_us=10_000))
    assert err.value.code == "queue_full"
    with pytest.raises(QueueFullError):
        queue.offer(make_event("partial", utterance_id=10, revision=1, text="p10", created_at_us=100, ttl_us=10_000))
    assert len(queue) == 3 and [e.utterance_id for e in queue.items()] == [6, 7, 8]
    assert queue.counters["refused_full"] == 2
    drained = queue.drain(1000)
    assert [e.utterance_id for e in drained] == [6, 7, 8] and len(queue) == 0
    assert queue.counters["drained"] == 3


def test_queue_drain_drops_expired_events_without_submission():
    queue = BoundedTranscriptQueue(4)
    queue.offer(make_event("partial", utterance_id=1, revision=1, text="old", created_at_us=100, ttl_us=50))
    queue.offer(make_event("partial", utterance_id=2, revision=1, text="new", created_at_us=100, ttl_us=1000))
    assert [e.utterance_id for e in queue.drain(150)] == [2]
    assert queue.counters["expired_on_drain"] == 1 and queue.counters["drained"] == 1


def test_worker_paused_consumer_keeps_backlog_bounded_and_coalesces_partials():
    clock = ManualClock(2_000_000)
    worker = make_worker(clock, auto_drain=False, max_queue=2, admission_open=False,
                         partial_interval_ms=100, partial_min_audio_ms=100)
    audio = np.concatenate([tone(800), silence(600)])
    max_len = 0
    all_events = []
    for start in range(0, len(audio), 1600):
        clock.advance(25_000)
        worker.submit_chunk(audio[start : start + 1600])
        all_events.extend(worker.pipeline.last_events)
        max_len = max(max_len, len(worker.queue))
        assert len(worker.queue) <= 2
    worker.finish()
    all_events.extend(worker.pipeline.last_events)
    assert max_len <= 2
    assert worker.queue.counters["coalesced_partials"] >= 1
    assert worker.queue.counters["offered"] == worker.pipeline.stats()["partial_events"] + worker.pipeline.stats()["final_events"]
    assert worker.host.dispatched == []
    queued_before_drain = len(worker.queue)
    assert queued_before_drain == 2
    drained_results = worker.drain(clock())
    assert len(drained_results) == 2
    assert [r.event_kind for r in drained_results] == ["partial", "final"]
    assert [r.ack.kind for r in drained_results] == ["Queued", "Finalized"]
    # Earlier superseded partials never reached the host; only newest text did.
    assert len(worker.host.events_named("voice.query.updated")) == 0
    final_event = [e for e in all_events if e.kind == "final"][0]
    assert worker.host.state.pending_of(1001).text == final_event.text
    worker.host.set_admission(True)
    assert worker.host.try_admit_front(clock())[0] == "started"
    assert worker.host.dispatched[0].text == final_event.text


def test_admitted_first_partial_makes_later_revisions_and_final_duplicate():
    clock = ManualClock(3_000_000)
    worker = make_worker(clock, admission_open=True)
    events, results = collect(worker, np.concatenate([tone(800), silence(600)]), clock=clock, step_us=25_000)
    partials = [e for e in events if e.kind == "partial"]
    finals = [e for e in events if e.kind == "final"]
    assert len(partials) >= 2 and len(finals) == 1
    assert results[0].ack.kind == "Accepted" and results[0].ack.round == 1
    assert all(r.ack.kind == "Duplicate" for r in results[1:])
    # Existing Host semantics: the first partial already became the request;
    # later partials/final do not modify it and final is not retroactive.
    assert len(worker.host.dispatched) == 1
    assert worker.host.dispatched[0].text == partials[0].text
    assert worker.host.dispatched[0].text != finals[0].text
    assert not worker.host.state.is_finalized(1001)
    assert worker.host.events_named("voice.query.finalized") == []


def test_barge_in_redirect_mid_speech_cancels_active_round_and_new_utterance_starts():
    clock = ManualClock(4_000_000)
    worker = make_worker(clock, admission_open=True, barge_in_mode="redirect")
    events, results = collect(worker, two_turn_audio(800, 600, 800), clock=clock, step_us=25_000)
    partials = [e for e in events if e.kind == "partial"]
    finals = [e for e in events if e.kind == "final"]
    uids = sorted({e.utterance_id for e in events})
    assert uids == [1001, 1002], "the second VAD segment is a new utterance"
    assert len([e for e in finals if e.utterance_id == 1001]) == 1
    assert len([e for e in finals if e.utterance_id == 1002]) == 1
    # control result is emitted at speech onset, before the new utterance's partial
    idx = next(i for i, r in enumerate(results) if r.event_kind == "barge_in_redirect")
    assert results[idx].indication.kind == "redirect" and not results[idx].indication.is_final
    assert results[idx].ack.kind == "Redirected"
    assert results[idx].ack.superseded == [1001]
    assert results[idx].ack.cancelled_rounds == [1]
    assert results[idx].ack.ignored == []
    assert all(r.event_kind in ("partial", "final") for r in results[:idx])
    assert results[idx + 1].event_kind == "partial" and results[idx + 1].utterance_id == 1002
    assert results[idx + 1].ack.kind == "Accepted" and results[idx + 1].ack.round == 2
    # first round was cancelled before its final was admitted; its late revisions are no-ops
    assert results[0].ack.kind == "Accepted" and results[0].ack.round == 1
    old_tail = [r for r in results[:idx] if r.utterance_id == 1001][1:]
    assert old_tail and all(r.ack.kind == "Duplicate" for r in old_tail)
    assert worker.host.rounds[1]["status"] == "ended"
    assert worker.host.rounds[1]["outcome"] == "voice_redirect"
    assert worker.host.active_voice_ids() == [1002]
    assert [d.round for d in worker.host.dispatched] == [1, 2]
    assert [d.utterance_id for d in worker.host.dispatched] == [1001, 1002]
    assert worker.barge_in_events and len(worker.barge_in_events) == 1
    # a late event for the redirected utterance is closed at the front end
    late = make_event("final", utterance_id=1001, revision=99, text="late old final",
                      created_at_us=clock(), ttl_us=10_000_000)
    seq_before = worker.bridge._next_seq
    res = worker.bridge.handle(late, clock())
    assert res.status == "late_after_final" and res.reason == "utterance_closed"
    assert worker.bridge._next_seq == seq_before
    assert worker.host.state.is_finalized(1001) is False
    redirected = worker.host.events_named("voice.redirected")
    assert len(redirected) == 1 and redirected[0]["reason"] == "voice_redirect"
    assert "late" not in repr(worker.host.events)


def test_barge_in_stop_is_deterministic_and_estops_later_speech():
    clock = ManualClock(5_000_000)
    worker = make_worker(clock, admission_open=True, barge_in_mode="stop")
    events, results = collect(worker, two_turn_audio(800, 600, 800), clock=clock, step_us=25_000)
    idx = next(i for i, r in enumerate(results) if r.event_kind == "barge_in_stop")
    stop_result = results[idx]
    assert stop_result.indication.kind == "stop" and not stop_result.indication.is_final
    assert stop_result.ack.kind == "Stopped" and stop_result.ack.reason == "voice_stop"
    assert stop_result.indication.reason == "barge_in_stop"
    assert all(r.ack.kind != "Rejected" for r in results[:idx])
    new_tail = [r for r in results[idx + 1 :] if r.utterance_id == 1002]
    assert new_tail and all(r.ack.kind == "Rejected" and r.ack.reason == "estopped" for r in new_tail)
    assert worker.host.estopped == "voice_stop"
    assert worker.host.rounds[1]["outcome"] == "voice_stop"
    assert len(worker.host.dispatched) == 1 and worker.host.dispatched[0].utterance_id == 1001
    assert len(worker.host.events_named("estop")) == 1
    assert worker.host.events_named("estop")[0] == {"reason": "voice_stop", "source": "voice"}
    assert worker.host.events_named("voice.stopped")[0]["detail"] == "barge_in_stop"
    assert worker.host.events_named("voice.stopped")[0]["reason"] == "voice_stop"
    assert len(worker.host.events_named("voice.stopped")) == 1
    # the audio pipeline still emitted local transcript hypotheses for the
    # second turn; they just never become host work after Stop.
    assert [e.kind for e in events if e.utterance_id == 1002].count("final") == 1


def test_permission_withdrawal_rejects_new_final_without_closure_and_fresh_id_works():
    clock = ManualClock(6_000_000)
    worker = make_worker(clock, admission_open=True)
    worker.host.revoke("fire")
    event = make_event("final", utterance_id=77, revision=1, text="final without fire",
                       created_at_us=clock(), ttl_us=10_000_000)
    res = worker.bridge.handle(event, clock())
    assert (res.status, res.reason) == ("host_rejected", "no_fire")
    assert res.ack.kind == "Rejected" and res.ack.reason == "no_fire"
    assert worker.host.dispatched == []
    assert not worker.host.state.is_finalized(77)
    assert worker.host.events_named("voice.query.finalized") == []
    worker.host.grant("fire")
    fresh = make_event("final", utterance_id=78, revision=1, text="fresh final",
                       created_at_us=clock(), ttl_us=10_000_000)
    fresh_res = worker.bridge.handle(fresh, clock())
    assert fresh_res.ack.kind == "Accepted" and fresh_res.ack.round == 1
    assert len(worker.host.dispatched) == 1 and worker.host.dispatched[0].utterance_id == 78


def test_permission_withdrawal_after_pending_audio_partial_blocks_admission_and_later_audio():
    clock = ManualClock(7_000_000)
    worker = make_worker(clock, admission_open=False, max_pending=4)
    # first 400 ms of tone is enough for VAD confirmation and one partial
    first_chunk = np.concatenate([tone(400), silence(80)])
    res1 = []
    ev1 = []
    for start in range(0, len(first_chunk), 1600):
        clock.advance(25_000)
        res1.extend(worker.submit_chunk(first_chunk[start : start + 1600]))
        ev1.extend(worker.pipeline.last_events)
    assert any(e.kind == "partial" for e in ev1)
    assert res1[0].ack.kind == "Queued" and res1[0].ack.reason == "voice_slots"
    assert worker.host.state.pending_len() == 1 and worker.host.dispatched == []
    # revoke the owner's fire grant while its utterance is still pending
    worker.host.revoke("fire")
    worker.host.set_admission(True)
    outcome = worker.host.try_admit_front(clock())
    assert outcome == ("rejected", "no_fire")
    assert worker.host.state.pending_len() == 0 and worker.host.dispatched == []
    assert any(e["reason"] == "no_fire" for e in worker.host.events_named("voice.rejected"))
    # keep streaming the same utterance: it is now known-but-not-pending, so
    # revisions/final are Duplicate no-ops forever (and never get dispatched).
    rest = np.concatenate([tone(500), silence(700)])
    events, results = collect(worker, rest, clock=clock, step_us=25_000)
    assert any(e.kind == "final" for e in events)
    assert results and all(r.ack.kind == "Duplicate" for r in results)
    assert worker.host.dispatched == []
    assert not worker.host.state.is_finalized(1001)
    assert worker.host.events_named("voice.query.finalized") == []


def test_queue_stats_report_actual_observed_peak_not_capacity():
    queue = BoundedTranscriptQueue(5)
    assert queue.stats()["max_events"] == 5 and queue.stats()["max_len_observed"] == 0
    for uid in (1, 2):
        queue.offer(make_event("partial", utterance_id=uid, revision=1, text=f"p{uid}", created_at_us=100, ttl_us=10_000))
    assert queue.stats()["current_len"] == 2 and queue.stats()["max_len_observed"] == 2
    # Coalescing in place does not increase the queue or the observed peak.
    assert queue.offer(make_event("partial", utterance_id=1, revision=2, text="p1new", created_at_us=100, ttl_us=10_000)) == "coalesced_partial"
    assert queue.stats()["max_len_observed"] == 2 and len(queue) == 2
    assert len(queue.drain(200)) == 2
    assert queue.stats()["current_len"] == 0 and queue.stats()["max_len_observed"] == 2
    # High-water mark persists after drain but equals real occupancy, not capacity.
    tiny = BoundedTranscriptQueue(2)
    tiny.offer(make_event("final", utterance_id=10, revision=1, text="f10", created_at_us=100, ttl_us=10_000))
    tiny.offer(make_event("final", utterance_id=11, revision=1, text="f11", created_at_us=100, ttl_us=10_000))
    assert tiny.stats()["max_len_observed"] == 2
    with pytest.raises(QueueFullError):
        tiny.offer(make_event("final", utterance_id=12, revision=1, text="f12", created_at_us=100, ttl_us=10_000))
    assert tiny.stats()["max_len_observed"] == 2 and tiny.stats()["counters"]["refused_full"] == 1
    assert len(tiny.drain(200)) == 2
    assert tiny.stats()["max_len_observed"] == 2


def test_worker_auto_drain_false_queue_full_propagates_and_counts_refusals():
    clock = ManualClock(1_000_000)
    worker = make_worker(clock, auto_drain=False, max_queue=1, admission_open=False)
    first = make_event("final", utterance_id=50, revision=1, text="first", created_at_us=clock(), ttl_us=10_000_000)
    second = make_event("final", utterance_id=51, revision=1, text="second", created_at_us=clock(), ttl_us=10_000_000)
    assert worker._enqueue(first) == []
    assert worker.queue.stats()["current_len"] == 1 and worker.queue.stats()["max_len_observed"] == 1
    with pytest.raises(QueueFullError):
        worker._enqueue(second)
    assert worker.queue_refusals == 1
    assert worker.queue.stats()["current_len"] == 1 and worker.queue.stats()["max_len_observed"] == 1
    assert [e.utterance_id for e in worker.queue.items()] == [50]
    assert worker.host.dispatched == []


def test_expired_control_ttl_is_half_open_and_never_executes_redirect_or_stop():
    """Reviewer follow-up: expired control events must have zero host effect."""
    clock = ManualClock(1_000_000)
    host = VoiceHostMirror(admission_open=True)
    bridge = VoiceBridge(VoiceGateMirror(), host, clock, control_ttl_us=100_000)
    active = make_event(
        "partial", utterance_id=10, revision=1, text="first active",
        created_at_us=clock(), ttl_us=10_000_000,
    )
    initial = bridge.handle(active, clock())
    assert initial.ack.kind == "Accepted" and initial.ack.round == 1
    stop = bridge.make_stop_event(11, reason="barge_in_stop")
    assert (stop.created_at_us, stop.valid_until_us) == (1_000_000, 1_100_000)
    clock.now_us = stop.valid_until_us  # half-open: exact boundary is expired
    seq_before = bridge._next_seq
    events_before = len(host.events)
    expired_stop = bridge.handle(stop, clock())
    assert (expired_stop.status, expired_stop.reason) == ("expired", "stale_event")
    assert expired_stop.event_kind == "barge_in_stop"
    assert expired_stop.ack is None and expired_stop.indication is None
    assert bridge._next_seq == seq_before
    assert len(host.events) == events_before
    assert host.estopped is None and host.active_voice_ids() == [10]
    assert host.rounds[1]["status"] == "active"
    assert host.events_named("estop") == [] and host.events_named("voice.stopped") == []
    assert [d.utterance_id for d in host.dispatched] == [10]
    # Redirect is also refused at its exact valid_until without touching the round.
    redirect = bridge.make_redirect_event(12, [10], reason="late redirect")
    assert (redirect.created_at_us, redirect.valid_until_us) == (1_100_000, 1_200_000)
    clock.now_us = redirect.valid_until_us
    seq_before = bridge._next_seq
    events_before = len(host.events)
    expired_redirect = bridge.handle(redirect, clock())
    assert (expired_redirect.status, expired_redirect.reason) == ("expired", "stale_event")
    assert expired_redirect.event_kind == "barge_in_redirect"
    assert expired_redirect.ack is None and expired_redirect.indication is None
    assert bridge._next_seq == seq_before and len(host.events) == events_before
    assert host.active_voice_ids() == [10]
    assert host.rounds[1]["status"] == "active" and host.rounds[1].get("outcome") is None
    assert host.events_named("voice.redirected") == []
    assert host.events_named("voice.stopped") == []


def test_valid_control_at_boundary_runs_once_and_replay_never_repeats_effects():
    clock = ManualClock(2_000_000)
    host = VoiceHostMirror(admission_open=True)
    bridge = VoiceBridge(VoiceGateMirror(), host, clock, control_ttl_us=100_000)
    active = make_event(
        "partial", utterance_id=20, revision=1, text="first active",
        created_at_us=clock(), ttl_us=10_000_000,
    )
    assert bridge.handle(active, clock()).ack.kind == "Accepted"
    stop = bridge.make_stop_event(21, reason="barge_in_stop")
    assert (stop.created_at_us, stop.valid_until_us) == (2_000_000, 2_100_000)
    clock.now_us = stop.valid_until_us - 1  # last valid microsecond
    first = bridge.handle(stop, clock())
    assert first.status == "submitted"
    assert first.ack.kind == "Stopped" and first.ack.reason == "voice_stop"
    assert first.indication.kind == "stop" and first.indication.reason == "barge_in_stop"
    assert host.estopped == "voice_stop"
    assert host.rounds[1]["outcome"] == "voice_stop"
    assert len(host.events_named("estop")) == 1
    assert len(host.events_named("voice.stopped")) == 1
    assert len(host.dispatched) == 1
    # Replaying the same still-valid control yields AlreadyStopped, not a second estop.
    seq_before = bridge._next_seq
    replay = bridge.handle(stop, clock())
    assert replay.status == "submitted"
    assert replay.ack.kind == "AlreadyStopped" and replay.ack.reason == "voice_stop"
    assert bridge._next_seq == seq_before + 1
    assert len(host.events_named("estop")) == 1
    assert len(host.events_named("voice.stopped")) == 1
    assert len(host.dispatched) == 1
    # At exact valid_until the replay is expired: no seq, ack, indication or event.
    clock.now_us = stop.valid_until_us
    seq_before = bridge._next_seq
    events_before = len(host.events)
    expired_replay = bridge.handle(stop, clock())
    assert (expired_replay.status, expired_replay.reason) == ("expired", "stale_event")
    assert expired_replay.ack is None and expired_replay.indication is None
    assert bridge._next_seq == seq_before and len(host.events) == events_before
    assert len(host.events_named("estop")) == 1


def test_worker_final_event_expires_before_post_run_admission_and_never_dispatches():
    clock = ManualClock(1_000_000)
    worker = make_worker(
        clock, admission_open=False, max_pending=2,
        ttl_partial_us=1_500_000, ttl_final_us=1_000_000,
    )
    audio = np.concatenate([tone(800), silence(600)])
    events, results = collect(worker, audio, clock=clock, step_us=25_000)
    finals = [e for e in events if e.kind == "final"]
    assert len(finals) == 1 and results[-1].ack.kind == "Finalized"
    assert finals[0].valid_until_us - finals[0].created_at_us == 1_000_000
    assert worker.host.pending_ids() == [finals[0].utterance_id]
    assert worker.host.dispatched == [] and worker.host.expired_pending == 0
    # Post-run simulated capacity release happens after the final event expired.
    clock.now_us = finals[0].valid_until_us
    try:
        admitted = worker.host.try_admit_all(clock())
    except Exception as error:  # pragma: no cover - failure clarity only
        raise AssertionError(f"admission raised instead of typed expired: {error!r}") from error
    assert admitted == [("expired", "stale_event")]
    assert worker.host.dispatched == [] and worker.host.pending_ids() == []
    assert worker.host.expired_pending == 1
    assert worker.host.events_named("voice.query") == []
    assert worker.host.events_named("voice.rejected")[-1]["reason"] == "stale_event"
    stats = worker.stats()
    assert stats["host"]["expired_pending"] == 1
    assert stats["host"]["pending_ids"] == [] and stats["host"]["dispatched_requests"] == 0
    assert stats["pipeline"]["final_events"] == 1
