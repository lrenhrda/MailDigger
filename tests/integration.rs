use std::fs;
use std::sync::Arc;

use mail_parser::{MessageParser, MimeHeaders};
use maildigger::browser::build_browser_html;
use maildigger::export::{export_single_message, export_thread};
use maildigger::index::{
    IndexProgress, MailIndex, SortOrder, build_index, default_index_path, is_index_valid,
};
use maildigger::mbox::read_message_raw;
use maildigger::search::{query_messages, query_threads};
use tempfile::TempDir;

fn sample_mbox() -> String {
    // Contains:
    // 1. Thread A (3 msgs): RFC 5322 In-Reply-To / References + base64 PDF attachment + >From line + prose "From time to time"
    // 2. Thread B (2 msgs): Gmail X-GM-THRID + X-Gmail-Labels + HTML-only message
    // 3. Thread C (2 msgs): Two replies sharing a missing parent Message-ID
    // 4. Thread D (1 msg): Standalone message from noreply
    concat!(
        "From alice@example.com Mon Jan 15 09:00:00 +0000 2024\n",
        "From: Alice Smith <alice@example.com>\n",
        "To: Bob Jones <bob@example.com>\n",
        "Date: Mon, 15 Jan 2024 09:00:00 +0000\n",
        "Subject: Q1 Budget Planning\n",
        "Message-ID: <msg-a1@example.com>\n",
        "Content-Type: text/plain; charset=utf-8\n",
        "\n",
        "Hi Bob,\n",
        "\n",
        "Let's review the quarterly forecast.\n",
        ">From my notes, we need to finalize this week.\n",
        "From time to time 2024 estimates shift.\n",
        "\n",
        "From bob@example.com Mon Jan 15 11:30:00 +0000 2024\n",
        "From: Bob Jones <bob@example.com>\n",
        "To: Alice Smith <alice@example.com>\n",
        "Date: Mon, 15 Jan 2024 11:30:00 +0000\n",
        "Subject: Re: Q1 Budget Planning\n",
        "Message-ID: <msg-a2@example.com>\n",
        "In-Reply-To: <msg-a1@example.com>\n",
        "References: <msg-a1@example.com>\n",
        "MIME-Version: 1.0\n",
        "Content-Type: multipart/mixed; boundary=\"BOUND42\"\n",
        "\n",
        "--BOUND42\n",
        "Content-Type: text/plain; charset=utf-8\n",
        "\n",
        "Attached is the revised spreadsheet and contract summary.\n",
        "--BOUND42\n",
        "Content-Type: application/pdf; name=\"q1-invoice.pdf\"\n",
        "Content-Disposition: attachment; filename=\"q1-invoice.pdf\"\n",
        "Content-Transfer-Encoding: base64\n",
        "\n",
        "JVBERi0xLjQKJSBkdW1teSBwZGYgY29udGVudAo=\n",
        "--BOUND42--\n",
        "\n",
        "From alice@example.com Tue Jan 16 14:00:00 +0000 2024\n",
        "From: Alice Smith <alice@example.com>\n",
        "To: Bob Jones <bob@example.com>\n",
        "Date: Tue, 16 Jan 2024 14:00:00 +0000\n",
        "Subject: Re: Q1 Budget Planning\n",
        "Message-ID: <msg-a3@example.com>\n",
        "References: <msg-a1@example.com> <msg-a2@example.com>\n",
        "Content-Type: text/plain; charset=utf-8\n",
        "\n",
        "Looks great, approved!\n",
        "\n",
        "From 173928374@xxx Wed Feb 20 10:00:00 +0000 2024\n",
        "X-GM-THRID: 999888777\n",
        "X-Gmail-Labels: Inbox,Important,Travel\n",
        "From: Airline Desk <flights@airline.test>\n",
        "To: me@gmail.com\n",
        "Date: Wed, 20 Feb 2024 10:00:00 +0000\n",
        "Subject: Flight Confirmation #ZX99\n",
        "Message-ID: <gm-1@airline.test>\n",
        "Content-Type: text/html; charset=utf-8\n",
        "\n",
        "<html><head><style>.x{color:red}</style></head><body><h1>Boarding Pass</h1><p>Gate &amp; Seat 14A — Departure Tokyo</p></body></html>\n",
        "\n",
        "From 173928375@xxx Thu Feb 21 08:15:00 +0000 2024\n",
        "X-GM-THRID: 999888777\n",
        "X-Gmail-Labels: Inbox,Travel\n",
        "From: Airline Desk <flights@airline.test>\n",
        "To: me@gmail.com\n",
        "Date: Thu, 21 Feb 2024 08:15:00 +0000\n",
        "Subject: Gate change notice\n",
        "Message-ID: <gm-2@airline.test>\n",
        "Content-Type: text/plain; charset=utf-8\n",
        "\n",
        "Your flight has moved to Gate B12.\n",
        "\n",
        "From carol@example.com Fri Mar 01 12:00:00 +0000 2024\n",
        "From: Carol <carol@example.com>\n",
        "To: team@example.com\n",
        "Date: Fri, 01 Mar 2024 12:00:00 +0000\n",
        "Subject: Re: Offsite ideas\n",
        "Message-ID: <orphan-reply-1@example.com>\n",
        "In-Reply-To: <missing-parent@example.com>\n",
        "Content-Type: text/plain; charset=utf-8\n",
        "\n",
        "I vote for mountains!\n",
        "\n",
        "From dave@example.com Fri Mar 01 13:00:00 +0000 2024\n",
        "From: Dave <dave@example.com>\n",
        "To: team@example.com\n",
        "Date: Fri, 01 Mar 2024 13:00:00 +0000\n",
        "Subject: Re: Offsite ideas\n",
        "Message-ID: <orphan-reply-2@example.com>\n",
        "In-Reply-To: <missing-parent@example.com>\n",
        "Content-Type: text/plain; charset=utf-8\n",
        "\n",
        "Seconding mountains!\n",
        "\n",
        "From - Sun Dec 01 18:00:00 2023\n",
        "From: No Reply <noreply@news.test>\n",
        "To: me@gmail.com\n",
        "Date: Sun, 01 Dec 2023 18:00:00 +0000\n",
        "Subject: Monthly Newsletter\n",
        "Message-ID: <news-1@news.test>\n",
        "Content-Type: text/plain; charset=utf-8\n",
        "\n",
        "Top stories from December 2023.\n",
    )
    .to_string()
}

#[test]
fn end_to_end_index_thread_search_and_export() {
    let dir = TempDir::new().unwrap();
    let mbox_path = dir.path().join("sample.mbox");
    let mbox_data = sample_mbox();
    fs::write(&mbox_path, &mbox_data).unwrap();

    let idx_path = default_index_path(&mbox_path);
    assert!(!is_index_valid(&mbox_path, &idx_path));

    let progress = Arc::new(IndexProgress::new(mbox_data.len() as u64));
    let stats = build_index(&mbox_path, &idx_path, progress).unwrap();

    // 8 messages grouped into 4 distinct threads:
    //   A (3 msgs), B (2 msgs via X-GM-THRID), C (2 msgs via missing parent), D (1 msg)
    assert_eq!(stats.message_count, 8);
    assert_eq!(stats.thread_count, 4);
    assert!(is_index_valid(&mbox_path, &idx_path));

    let index = MailIndex::open(&idx_path).unwrap();

    // All threads ordered newest first
    let (threads, total_t) = query_threads(&index, "", SortOrder::NewestFirst, 50, 0).unwrap();
    assert_eq!(total_t, 4);
    assert_eq!(threads.len(), 4);

    // Full-text body search inside HTML-only message
    let (hits, total_h) = query_threads(&index, "Tokyo", SortOrder::NewestFirst, 50, 0).unwrap();
    assert_eq!(total_h, 1);
    assert_eq!(hits[0].message_count, 2);
    assert_eq!(hits[0].matched_count, Some(1));

    // Gmail label filter
    let (travel, total_tr) =
        query_messages(&index, "label:important", SortOrder::NewestFirst, 50, 0).unwrap();
    assert_eq!(total_tr, 1);
    assert!(travel[0].subject.contains("Flight Confirmation"));

    // Attachment filter + filename filter
    let (atts, total_a) = query_messages(
        &index,
        "has:attachment file:q1-invoice",
        SortOrder::NewestFirst,
        50,
        0,
    )
    .unwrap();
    assert_eq!(total_a, 1);
    assert_eq!(atts[0].attachment_count, 1);

    // Date range filter (only 2023 newsletter)
    let (old_msgs, total_old) =
        query_messages(&index, "before:2023-12-31", SortOrder::NewestFirst, 50, 0).unwrap();
    assert_eq!(total_old, 1);
    assert!(old_msgs[0].subject.contains("Newsletter"));

    // Negation filter
    let (_, non_noreply) =
        query_messages(&index, "-from:noreply", SortOrder::NewestFirst, 50, 0).unwrap();
    assert_eq!(non_noreply, 7);

    // Verify Thread A (3 messages) and export the whole thread as .eml files
    let (budget_threads, _) =
        query_threads(&index, "from:alice \"quarterly forecast\"", SortOrder::NewestFirst, 10, 0)
            .unwrap();
    assert_eq!(budget_threads.len(), 1);
    let budget_tid = budget_threads[0].thread_id;
    let budget_msgs = index.get_thread_messages(budget_tid).unwrap();
    assert_eq!(budget_msgs.len(), 3);

    let export_dir = dir.path().join("exports");
    let thread_res = export_thread(&mbox_path, &index, budget_tid, &export_dir, true).unwrap();
    assert_eq!(thread_res.files_written.len(), 3);

    // Check first exported .eml: no `From ` envelope line, `>From ` unescaped cleanly
    let eml1_bytes = fs::read(&thread_res.files_written[0]).unwrap();
    assert!(!eml1_bytes.starts_with(b"From alice@"));
    let eml1_text = String::from_utf8_lossy(&eml1_bytes);
    assert!(eml1_text.contains("\nFrom my notes, we need to finalize this week."));
    assert!(eml1_text.contains("From time to time 2024 estimates shift."));

    // Check second exported .eml: lossless attachment preserved byte-for-byte
    let eml2_bytes = fs::read(&thread_res.files_written[1]).unwrap();
    let parsed_eml2 = MessageParser::default().parse(&eml2_bytes).unwrap();
    assert_eq!(parsed_eml2.attachment_count(), 1);
    let att = parsed_eml2.attachments().next().unwrap();
    assert_eq!(att.attachment_name(), Some("q1-invoice.pdf"));
    assert_eq!(att.contents(), b"%PDF-1.4\n% dummy pdf content\n");

    // Check single-message export directly into flat export dir
    let single_res = export_single_message(&mbox_path, &budget_msgs[2], &export_dir).unwrap();
    assert_eq!(single_res.files_written.len(), 1);
    assert!(single_res.files_written[0].exists());

    // Verify browser HTML rendering for the HTML-only Gmail flight message
    let mut mbox_file = fs::File::open(&mbox_path).unwrap();
    let raw_flight =
        read_message_raw(&mut mbox_file, travel[0].offset, travel[0].length).unwrap();
    let (browser_doc, used_html) = build_browser_html(&raw_flight);
    assert!(used_html);
    assert!(browser_doc.contains("Flight Confirmation #ZX99"));
    assert!(browser_doc.contains("Boarding Pass"));
    assert!(browser_doc.contains("sandbox=\"allow-popups allow-popups-to-escape-sandbox\""));
}
