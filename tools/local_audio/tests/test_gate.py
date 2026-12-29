import math

import pytest

from local_audio import VoiceGateError, VoiceGateMirror, VoiceHostMirror, VoiceStateMirror
from local_audio.gate import MAX_STOP_REASON_BYTES, truncate_utterance


def codes(callable_):
    with pytest.raises(VoiceGateError) as info:
        callable_()
    return info.value.code


def test_gate_checked_construction_matches_rust_contract():
    gate = VoiceGateMirror()
    assert codes(lambda: gate.query(0, 1, "hi", None, 10)) == "invalid_sequence"
    assert codes(lambda: gate.query(1, 0, "hi", None, 10)) == "invalid_utterance"
    assert codes(lambda: gate.query(1, 1, None, None, 10)) == "missing_transcript"
    assert codes(lambda: gate.query(1, 1, "  ", None, 10)) == "empty_transcript"
    assert codes(lambda: gate.query(1, 1, "x" * 1_048_577, None, 10)) == "transcript_too_large"
    for bad in (float("nan"), float("inf"), float("-inf"), -0.1, 1.1, True):
        assert codes(lambda bad=bad: gate.query(1, 1, "hi", bad, 10)) == "invalid_confidence"
    q = gate.query(1, 7, "hello", 0.75, 10)
    assert (q.kind, q.seq, q.utterance_id, q.text, q.confidence, q.at_us) == ("query", 1, 7, "hello", 0.75, 10)
    assert not q.is_final
    qf = gate.query_final(2, 7, "hello final", 0.8, 20)
    assert qf.kind == "query" and qf.is_final and qf.text == "hello final"
    assert codes(lambda: gate.query_final(0, 1, "hi", None, 10)) == "invalid_sequence"
    assert codes(lambda: gate.query_final(1, 0, "hi", None, 10)) == "invalid_utterance"
    assert codes(lambda: gate.query_final(1, 1, "  ", None, 10)) == "empty_transcript"
    assert codes(lambda: gate.redirect(1, 1, [], 10)) == "empty_supersedes"
    assert codes(lambda: gate.redirect(1, 1, list(range(65)), 10)) == "too_many_supersedes"
    r = gate.redirect(4, 9, [7, 7], 40)
    assert r.kind == "redirect" and r.supersedes == (7, 7) and not r.is_final
    s = gate.stop(3, 8, "safety", 30)
    assert s.kind == "stop" and s.reason == "safety" and not s.is_final
    assert gate.stop(4, 8, "", 31).reason is None, "empty stop reason collapses to None like Rust"
    assert codes(lambda: gate.stop(5, 8, "x" * (MAX_STOP_REASON_BYTES + 1), 32)) == "stop_reason_too_long"
    # at_us is data; zero is allowed.
    assert gate.query(6, 8, "hi", None, 0).at_us == 0


def test_utf8_truncation_and_confidence_edge():
    assert truncate_utterance("你好世界", 4) == ("你", 12, True)
    assert truncate_utterance("abc", 3) == ("abc", 3, False)
    assert truncate_utterance("ab", 0) == ("", 2, True)
    gate = VoiceGateMirror()
    assert gate.query(1, 1, "hi", 0.0, 1).confidence == 0.0
    assert gate.query(2, 1, "hi", 1.0, 1).confidence == 1.0


def test_state_merge_partials_queue_bound_dedupe_and_final_closure():
    st = VoiceStateMirror(2, 4)
    assert st.pending_len() == 0 and st.last_seq is None
    st.check_sequence(1)
    assert st.submit_query(1, 10, "abcdef", None, 100) == ("new", 10)
    p = st.pending_of(10)
    assert p.text == "abcd" and p.original_bytes == 6 and p.truncated
    st.check_sequence(2)
    assert st.submit_query(2, 10, "final", 0.9, 110) == ("updated", 10)
    assert st.pending_len() == 1
    assert st.pending_of(10).confidence == 0.9 and st.pending_of(10).seq == 2
    # partial update without confidence keeps the earlier confidence
    st.check_sequence(3)
    assert st.submit_query(3, 10, "fina", None, 120) == ("updated", 10)
    assert st.pending_of(10).confidence == 0.9
    st.check_sequence(4)
    assert st.submit_query(4, 11, "second", None, 130) == ("new", 11)
    st.check_sequence(5)
    assert codes(lambda: st.submit_query(5, 12, "overflow", None, 140)) == "queue_full"
    assert st.pending_len() == 2
    assert st.take_pending(10).text == "fina"
    st.check_sequence(6)
    assert st.submit_query(6, 10, "late partial", None, 150) == ("duplicate", 10)
    assert st.submit_query_final(7, 10, "late final", None, 160) == ("duplicate", 10)
    assert not st.is_finalized(10)
    assert st.supersede_pending([11, 11, 999]) == [11]
    assert st.pending_len() == 0
    st.check_sequence(8)
    assert st.submit_query(8, 11, "again", None, 170) == ("duplicate", 11)
    assert codes(lambda: st.check_sequence(8)) == "sequence_replay"
    assert codes(lambda: st.check_sequence(0)) == "invalid_sequence"


def test_state_final_closure_late_rejected_without_mutation_and_bounded_eviction():
    st = VoiceStateMirror(1, 64)
    assert st.submit_query(1, 10, "early partial", 0.2, 100) == ("new", 10)
    assert st.submit_query_final(2, 10, "final revision", 0.9, 110) == ("updated", 10)
    assert st.is_finalized(10)
    closed = st.pending_of(10)
    snapshot = (closed.text, closed.confidence, closed.seq, closed.at_us, closed.original_bytes, closed.truncated)
    assert snapshot == ("final revision", 0.9, 2, 110, 14, False)
    for n, final in ((3, False), (4, True)):
        fn = st.submit_query_final if final else st.submit_query
        assert codes(lambda fn=fn, n=n: fn(n, 10, "late", 0.1, 120 + n)) == "utterance_finalized"
    p = st.pending_of(10)
    assert (p.text, p.confidence, p.seq, p.at_us, p.original_bytes, p.truncated) == snapshot
    assert st.take_pending(10).text == "final revision"
    assert codes(lambda: st.submit_query(5, 10, "after dispatch", None, 0)) == "utterance_finalized"
    assert st.submit_query(6, 20, "nonfinal", None, 150) == ("new", 20)
    assert st.take_pending(20).text == "nonfinal"
    assert st.submit_query_final(7, 20, "final after dispatch", 0.3, 160) == ("duplicate", 20)
    assert not st.is_finalized(20)
    # finalized flags live inside bounded known history (max_pending=1 -> 32 ids)
    for n in range(32):
        new_id = 1000 + n
        assert st.submit_query(100 + n, new_id, "new known id", None, 200 + n) == ("new", new_id)
        st.take_pending(new_id)
    assert not st.is_known(10) and not st.is_finalized(10)
    assert st.submit_query(200, 10, "reused", None, 300) == ("new", 10)


def test_state_clear_pending_keeps_known_and_finalized():
    st = VoiceStateMirror(2, 64)
    assert st.submit_query(1, 30, "partial", None, 0) == ("new", 30)
    assert st.submit_query_final(2, 30, "closed", 0.8, 10) == ("updated", 30)
    assert st.clear_pending() == [30]
    assert st.pending_len() == 0 and st.is_known(30) and st.is_finalized(30)
    assert codes(lambda: st.submit_query(3, 30, "late", None, 20)) == "utterance_finalized"


def test_host_disabled_does_not_consume_sequence_or_emit():
    host = VoiceHostMirror(enabled=False)
    gate = VoiceGateMirror()
    ack = host.voice_indication(gate.query(1, 1, "hello", None, 10), 100)
    assert ack.kind == "Rejected" and ack.reason == "voice_disabled"
    assert host.events == [] and host.state.last_seq is None and not host.dispatched
    host.enabled = True
    ack = host.voice_indication(gate.query(1, 1, "hello", None, 10), 101)
    assert ack.kind == "Accepted" and ack.round == 1


def test_host_pending_partial_merge_then_final_admission_uses_last_text():
    host = VoiceHostMirror(admission_open=False)
    gate = VoiceGateMirror()
    ack1 = host.voice_indication(gate.query(1, 7, "hello", 0.4, 100), 1000)
    assert (ack1.kind, ack1.reason, ack1.queue_len) == ("Queued", "voice_slots", 1)
    ack2 = host.voice_indication(gate.query(2, 7, "hello world", 0.7, 200), 2000)
    assert (ack2.kind, ack2.queue_len, ack2.text_bytes) == ("Updated", 1, 11)
    ack3 = host.voice_indication(gate.query_final(3, 7, "hello world!", 0.9, 300), 3000)
    assert (ack3.kind, ack3.queue_len) == ("Finalized", 1)
    assert host.state.is_finalized(7) and host.state.pending_len() == 1
    assert host.dispatched == []
    # late revisions after final are typed rejected and do not mutate pending
    ack4 = host.voice_indication(gate.query_final(4, 7, "stale", 0.1, 400), 4000)
    assert (ack4.kind, ack4.reason) == ("Rejected", "utterance_finalized")
    assert host.state.pending_of(7).text == "hello world!" and host.state.pending_of(7).seq == 3
    host.set_admission(True)
    outcome = host.try_admit_front(5000)
    assert outcome == ("started", 1)
    assert host.state.pending_len() == 0 and not host.dispatched[0].text == "hello"
    assert host.dispatched[0].text == "hello world!" and host.dispatched[0].seq == 3
    assert host.dispatched[0].confidence == 0.9 and host.dispatched[0].at_us == 300
    names = [name for name, _ in host.events]
    assert names.count("voice.query.finalized") == 1
    assert names.count("voice.query.updated") == 1
    assert names.count("voice.queued") == 1
    assert names.count("voice.query") == 1
    # Host events never carry transcript text
    for name, data in host.events:
        assert "text" not in data and "hello" not in repr(data)


def test_host_first_partial_admitted_makes_later_revisions_duplicate_no_retroactive_final():
    host = VoiceHostMirror(admission_open=True)
    gate = VoiceGateMirror()
    ack1 = host.voice_indication(gate.query(1, 21, "hello", None, 50), 100)
    assert ack1.kind == "Accepted" and ack1.round == 1
    ack2 = host.voice_indication(gate.query(2, 21, "hello world", 0.8, 60), 200)
    assert (ack2.kind, ack2.round) == ("Duplicate", None)
    ack3 = host.voice_indication(gate.query_final(3, 21, "final words", 0.9, 70), 300)
    assert (ack3.kind, ack3.round) == ("Duplicate", None)
    assert len(host.dispatched) == 1 and host.dispatched[0].text == "hello"
    assert not host.state.is_finalized(21)
    assert host.events_named("voice.query.finalized") == []
    assert host.events_named("voice.query.duplicate")[-1]["utterance_id"] == 21
    # a final on a pending id appears only one voice.query.finalized event; here none
    assert host.active_voice_ids() == [21]


def test_host_max_pending_queue_full_explicit_reject_and_final_not_closed():
    host = VoiceHostMirror(max_pending=1, admission_open=False)
    gate = VoiceGateMirror()
    assert host.voice_indication(gate.query(1, 10, "first", None, 10), 100).kind == "Queued"
    ack2 = host.voice_indication(gate.query(2, 11, "second", None, 20), 200)
    # rejection ack leaves queue_len at its default 0, as Rust voice_reject_ack does
    assert (ack2.kind, ack2.reason, ack2.queue_len) == ("Rejected", "queue_full", 0)
    assert host.state.pending_len() == 1
    ack3 = host.voice_indication(gate.query_final(3, 11, "second final", 0.5, 30), 300)
    assert (ack3.kind, ack3.reason) == ("Rejected", "queue_full")
    assert not host.state.is_finalized(11) and not host.dispatched
    assert host.voice_indication(gate.query(4, 10, "first final", None, 40), 400).kind == "Updated"
    assert host.state.pending_len() == 1
    # queue-full rejections consumed seq; a later lowered seq is replay
    replay = host.voice_indication(gate.query(3, 12, "third", None, 50), 500)
    assert (replay.kind, replay.reason) == ("Rejected", "sequence_replay")
    host.set_admission(True)
    assert host.try_admit_front(600) == ("started", 1)
    assert host.dispatched[0].utterance_id == 10 and host.dispatched[0].text == "first final"


def test_host_new_final_rejected_no_fire_records_no_closure_no_dispatch():
    host = VoiceHostMirror(admission_open=False)
    host.revoke("fire")
    gate = VoiceGateMirror()
    ack = host.voice_indication(gate.query_final(1, 50, "final without fire", 0.8, 10), 100)
    assert (ack.kind, ack.reason) == ("Rejected", "no_fire")
    assert not host.state.is_finalized(50)
    assert host.state.pending_len() == 0 and host.dispatched == []
    assert host.events_named("voice.query.finalized") == []
    # known after the rejected final, not finalized: same id now gives Duplicate
    host.grant("fire")
    ack2 = host.voice_indication(gate.query_final(2, 50, "retry final", 0.8, 20), 200)
    assert ack2.kind == "Duplicate" and not host.state.is_finalized(50)
    assert host.dispatched == []
    # a fresh id after restoring fire still needs admission open
    host.set_admission(True)
    ack3 = host.voice_indication(gate.query_final(3, 51, "fresh final", 0.8, 30), 300)
    assert ack3.kind == "Accepted" and ack3.round == 1
    assert host.dispatched[0].utterance_id == 51


def test_permission_withdrawal_while_pending_rejects_pending_without_dispatch():
    host = VoiceHostMirror(admission_open=False, max_pending=4)
    gate = VoiceGateMirror()
    ack1 = host.voice_indication(gate.query(1, 60, "pending", None, 10), 100)
    assert (ack1.kind, ack1.reason) == ("Queued", "voice_slots")
    assert host.state.pending_len() == 1
    host.revoke("fire")
    host.set_admission(True)  # capacity returns, but the owner lost fire
    outcome = host.try_admit_front(200)
    assert outcome == ("rejected", "no_fire")
    assert host.state.pending_len() == 0 and host.dispatched == []
    rejected = host.events_named("voice.rejected")
    assert any(e["utterance_id"] == 60 and e["reason"] == "no_fire" for e in rejected)
    assert not host.state.is_finalized(60) and host.state.is_known(60)
    # late partial for the rejected id is a known no-op, not a new dispatch
    ack2 = host.voice_indication(gate.query(2, 60, "late after revocation", None, 20), 300)
    assert ack2.kind == "Duplicate" and host.dispatched == []


@pytest.mark.parametrize("missing, reason", [("inference", "no_inference"), ("commit", "no_commit")])
def test_host_missing_inference_or_commit_right_is_rejected(missing, reason):
    host = VoiceHostMirror(admission_open=True)
    host.revoke(missing)
    gate = VoiceGateMirror()
    ack = host.voice_indication(gate.query(1, 70, "hello", None, 10), 100)
    assert (ack.kind, ack.reason) == ("Rejected", reason)
    assert host.dispatched == [] and host.state.pending_len() == 0


def test_host_redirect_cancels_only_named_voice_rounds_and_pending():
    host = VoiceHostMirror(admission_open=True)
    gate = VoiceGateMirror()
    a1 = host.voice_indication(gate.query(1, 100, "first active", None, 10), 100)
    assert a1.kind == "Accepted" and a1.round == 1
    host.set_admission(False)
    a2 = host.voice_indication(gate.query(2, 101, "pending second", None, 20), 200)
    assert a2.kind == "Queued"
    redirect = gate.redirect(3, 102, [100, 101, 999, 888], 30)
    ack = host.voice_indication(redirect, 300)
    assert ack.kind == "Redirected"
    assert ack.superseded == [101, 100], "pending removals first, then cancelled active rounds"
    assert ack.ignored == [999, 888]
    assert ack.cancelled_rounds == [1]
    assert ack.queue_len == 0 and host.state.pending_len() == 0
    assert host.rounds[1]["status"] == "ended" and host.rounds[1]["outcome"] == "voice_redirect"
    assert host.active_voice_ids() == []
    ev = host.events_named("voice.redirected")[-1]
    assert ev["superseded"] == [101, 100] and ev["ignored"] == [999, 888] and ev["cancelled_rounds"] == [1]
    # late partial of a redirected known id is a no-op; new id may use capacity
    host.set_admission(True)
    late = host.voice_indication(gate.query(4, 100, "late old", None, 40), 400)
    assert late.kind == "Duplicate"
    fresh = host.voice_indication(gate.query(5, 103, "fresh", None, 50), 500)
    assert fresh.kind == "Accepted" and fresh.round == 2
    assert [d.utterance_id for d in host.dispatched] == [100, 103]


def test_host_stop_is_deterministic_and_estopped_for_later_queries():
    host = VoiceHostMirror(admission_open=True)
    gate = VoiceGateMirror()
    assert host.voice_indication(gate.query(1, 200, "active", None, 10), 100).kind == "Accepted"
    host.set_admission(False)
    assert host.voice_indication(gate.query(2, 201, "pending", None, 20), 200).kind == "Queued"
    ack = host.voice_indication(gate.stop(3, 202, "local safety", 30), 300)
    assert (ack.kind, ack.reason) == ("Stopped", "voice_stop")
    assert host.estopped == "voice_stop"
    assert host.state.pending_len() == 0 and host.active_voice_ids() == []
    assert host.rounds[1]["status"] == "ended" and host.rounds[1]["outcome"] == "voice_stop"
    estops = host.events_named("estop")
    assert estops == [{"reason": "voice_stop", "source": "voice"}]
    stopped = host.events_named("voice.stopped")
    assert stopped and stopped[0]["detail"] == "local safety"
    assert host.voice_indication(gate.stop(4, 203, None, 40), 400).kind == "AlreadyStopped"
    rejected = host.voice_indication(gate.query(5, 204, "after stop", None, 50), 500)
    assert (rejected.kind, rejected.reason) == ("Rejected", "estopped")
    assert len(host.events_named("estop")) == 1
    assert [d.utterance_id for d in host.dispatched] == [200]
