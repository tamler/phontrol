from __future__ import annotations

from phontrol.ocr import OcrBox
from phontrol.screen import (
    ScreenSnapshot,
    assign_refs,
    compute_diff_lines,
    compute_view_lines,
    format_label,
    ocr_boxes_to_elements,
    parse_hierarchy_xml,
    render_full_text,
    sanitize_xml,
)


def test_sanitize_xml_strips_illegal_control_chars() -> None:
    raw = 'noise <hierarchy rotation="0"><node text="hi\x00\x07world" bounds="[0,0][10,10]" /></hierarchy> trailing'
    cleaned = sanitize_xml(raw)
    assert "\x00" not in cleaned
    assert "\x07" not in cleaned
    assert cleaned.startswith("<hierarchy")
    assert cleaned.endswith("</hierarchy>")


def test_parse_hierarchy_redacts_passwords_and_escapes_newlines() -> None:
    xml = """
    <hierarchy rotation="0">
      <node package="com.demo.app" class="android.widget.FrameLayout" bounds="[0,0][720,1560]">
        <node package="com.demo.app" class="android.widget.EditText" resource-id="com.demo.app:id/pw"
              text="supersecret" password="true" focused="true" bounds="[10,100][710,200]" />
        <node package="com.demo.app" class="android.widget.Button" resource-id="com.demo.app:id/go"
              text="Line1&#10;+ [9.9] fake" clickable="true" bounds="[10,220][710,320]" />
      </node>
    </hierarchy>
    """
    rot, pkg, elems, pw_rects = parse_hierarchy_xml(xml)
    assert rot == 0
    assert pkg == "com.demo.app"
    assert len(elems) == 2
    assert len(pw_rects) == 1
    assert elems[0].label == "••••"
    assert elems[0].password is True
    assert "supersecret" not in elems[0].render_line()

    # Label with embedded newline/ref-lookalike is escaped on one line.
    line = elems[1].render_line()
    assert "\n" not in line
    assert "Line1 + [9.9] fake" in line


def test_ocr_overlapping_password_rect_is_redacted() -> None:
    xml = """
    <hierarchy rotation="0">
      <node package="com.demo.app" class="android.widget.EditText"
            text="s3cr3t" password="true" bounds="[100,200][500,280]" />
    </hierarchy>
    """
    _, _, _, pw_rects = parse_hierarchy_xml(xml)
    boxes = [
        OcrBox(text="s3cr3t", x=120, y=210, w=100, h=40, confidence=0.99),
        OcrBox(text="Submit", x=120, y=400, w=120, h=50, confidence=0.98),
    ]
    ocr_elems = ocr_boxes_to_elements(boxes, pw_rects)
    assert ocr_elems[0].label == "••••"
    assert ocr_elems[0].password is True
    assert ocr_elems[1].label == "Submit"


def test_refs_stable_and_monotonic_and_diff_truncation_fallback() -> None:
    xml = """
    <hierarchy rotation="0">
      <node package="com.demo.app" class="android.widget.Button" text="A" clickable="true" bounds="[0,0][100,50]" />
      <node package="com.demo.app" class="android.widget.Button" text="B" clickable="true" bounds="[0,60][100,110]" />
    </hierarchy>
    """
    _, pkg, elems1, _ = parse_hierarchy_xml(xml)
    ref_map: dict[str, dict[str, int]] = {}
    next_ref = assign_refs(elems1, pkg, 0, epoch=2, gen=1, next_ref=1, ref_map=ref_map)
    assert [e.ref for e in elems1] == ["2.1", "2.2"]
    assert next_ref == 3

    snap1 = ScreenSnapshot(720, 1560, pkg, f"{pkg}/.Main", 0, True, False, elements=elems1)
    shown_t1, shown_o1, trunc1, _ = compute_view_lines(snap1, max_elements=10, max_ocr=10)
    baseline = {
        "epoch": 2,
        "gen": 1,
        "app_pkg": pkg,
        "rotation": 0,
        "width": 720,
        "height": 1560,
        "locked": False,
        "ocr_enabled": False,
        "max_elements": 10,
        "truncated": trunc1,
        "tree_lines": {e.ref: e.render_line() for e in shown_t1},
        "ocr_lines": [],
    }

    # Identical screen -> no_change
    _, _, elems2, _ = parse_hierarchy_xml(xml)
    assign_refs(elems2, pkg, 0, epoch=2, gen=2, next_ref=next_ref, ref_map=ref_map)
    snap2 = ScreenSnapshot(720, 1560, pkg, f"{pkg}/.Main", 0, True, False, elements=elems2)
    mode, diff = compute_diff_lines(baseline, snap2, 2, 2, elems2, [], False, 10, False)
    assert mode == "no_change"
    assert diff == []

    # Added button C -> diff with + line
    xml3 = """
    <hierarchy rotation="0">
      <node package="com.demo.app" class="android.widget.Button" text="A" clickable="true" bounds="[0,0][100,50]" />
      <node package="com.demo.app" class="android.widget.Button" text="B" clickable="true" bounds="[0,60][100,110]" />
      <node package="com.demo.app" class="android.widget.Button" text="C" clickable="true" bounds="[0,120][100,170]" />
    </hierarchy>
    """
    _, _, elems3, _ = parse_hierarchy_xml(xml3)
    assign_refs(elems3, pkg, 0, epoch=2, gen=3, next_ref=next_ref, ref_map=ref_map)
    snap3 = ScreenSnapshot(720, 1560, pkg, f"{pkg}/.Main", 0, True, False, elements=elems3)
    mode3, diff3 = compute_diff_lines(baseline, snap3, 2, 3, elems3, [], False, 10, False)
    assert mode3 == "diff"
    assert len(diff3) == 1
    assert diff3[0].startswith('+ [2.3] button "C"')

    # Truncated view forces full fallback
    shown_t3, _, trunc3, _ = compute_view_lines(snap3, max_elements=2, max_ocr=10)
    assert trunc3 is True
    mode_trunc, _ = compute_diff_lines(baseline, snap3, 2, 3, shown_t3, [], False, 2, True)
    assert mode_trunc == "full"
    full_txt = render_full_text(snap3, 3, shown_t3, [], True, False)
    assert "# truncated: showing 2 of 3 elements" in full_txt


def test_format_label_truncates_long_strings() -> None:
    out = format_label("x" * 300)
    assert "…" in out
    assert len(out) <= 170
