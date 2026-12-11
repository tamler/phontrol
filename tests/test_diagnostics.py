from __future__ import annotations

from phontrol.diagnostics import filter_logcat_lines, parse_gfxinfo

SAMPLE_LOGCAT = """
12-11 20:00:01.001  9999  9999 I OtherApp: unrelated noise
12-11 20:00:01.100  1234  1234 I GameMain: boot complete
12-11 20:00:01.200  1235  1235 W GameWorker: worker low mem
12-11 20:00:02.000  5555  5555 E AndroidRuntime: FATAL EXCEPTION: main
12-11 20:00:02.001  5555  5555 E AndroidRuntime: Process: com.studio.game, PID: 5555
12-11 20:00:02.002  5555  5555 E AndroidRuntime: java.lang.NullPointerException: boom
12-11 20:00:03.000  1000  1020 E ActivityManager: ANR in com.studio.game (com.studio.game/.Main)
12-11 20:00:03.001  1000  1020 E ActivityManager: PID: 5555
12-11 20:00:03.002  1000  1020 E ActivityManager: Reason: Input dispatching timed out
12-11 20:00:04.000  8888  8888 I Launcher: clicked com.studio.game icon
""".strip()


def test_filter_logcat_attributes_dead_pid_crashes_and_anrs() -> None:
    entries, truncated = filter_logcat_lines(
        raw_logcat=SAMPLE_LOGCAT,
        pkg="com.studio.game",
        live_pids={
            1234,
            1235,
        },  # includes main + :worker, NOT dead crash PID 5555 or system_server 1000
        min_level="I",
        crash_only=False,
        strict_attribution=False,
        max_lines=100,
    )
    assert truncated is False
    by_attr = [e.attribution for e in entries]
    assert "pid_match" in by_attr
    assert "crash_block" in by_attr
    assert "anr_block" in by_attr
    assert "pkg_mention" in by_attr
    assert not any("OtherApp" in e.line for e in entries)

    strict_entries, _ = filter_logcat_lines(
        raw_logcat=SAMPLE_LOGCAT,
        pkg="com.studio.game",
        live_pids={1234, 1235},
        strict_attribution=True,
    )
    assert not any(e.attribution == "pkg_mention" for e in strict_entries)

    crash_entries, _ = filter_logcat_lines(
        raw_logcat=SAMPLE_LOGCAT,
        pkg="com.studio.game",
        live_pids={1234, 1235},
        crash_only=True,
    )
    assert all(e.attribution in ("crash_block", "anr_block") for e in crash_entries)
    assert len(crash_entries) == 6


def test_anr_attribution_does_not_match_prefix_sibling_package() -> None:
    other_anr = (
        "12-11 20:00:03.000  1000  1020 E ActivityManager: ANR in com.example.other (com.example.other/.Main)\n"
        "12-11 20:00:03.001  1000  1020 E ActivityManager: Reason: Input dispatching timed out\n"
    )
    entries, _ = filter_logcat_lines(
        raw_logcat=other_anr,
        pkg="com.example",
        live_pids=set(),
        crash_only=False,
        strict_attribution=False,
    )
    assert entries == []


def test_parse_gfxinfo_available_and_unavailable() -> None:
    hwui = """
    Total frames rendered: 120
    Janky frames: 6 (5.00%)
    50th percentile: 7ms
    90th percentile: 14ms
    95th percentile: 18ms
    99th percentile: 25ms
    """
    parsed = parse_gfxinfo(hwui)
    assert parsed["available"] is True
    assert parsed["total_frames"] == 120
    assert parsed["p95_ms"] == 18

    vulkan_game = "Total frames rendered: 0\n"
    unavail = parse_gfxinfo(vulkan_game)
    assert unavail["available"] is False
    assert "SurfaceView" in unavail["reason"]
