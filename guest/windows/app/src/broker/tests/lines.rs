use super::super::lines::{Lines, NoLine, Source};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{Error, ErrorKind, Result};
use std::time::{Duration, Instant};

/// Gives these pieces one read each, and then the end.
#[derive(Default)]
struct Pieces {
    pieces: RefCell<VecDeque<Vec<u8>>>,
    /// How long each read takes.
    slowness: Duration,
    reads: Cell<usize>,
    most_room: Cell<usize>,
}

impl Pieces {
    fn new(pieces: &[&[u8]]) -> Self {
        Self { pieces: RefCell::new(pieces.iter().map(|piece| piece.to_vec()).collect()), ..Self::default() }
    }
}

impl Source for Pieces {
    fn read(&self, buffer: &mut [u8], until: Option<Instant>) -> Result<usize> {
        std::thread::sleep(self.slowness);
        self.reads.set(self.reads.get() + 1);
        self.most_room.set(self.most_room.get().max(buffer.len()));
        if until.is_some_and(|until| Instant::now() >= until) {
            return Err(ErrorKind::TimedOut.into());
        }
        let mut pieces = self.pieces.borrow_mut();
        let Some(mut piece) = pieces.pop_front() else { return Err(Error::from(ErrorKind::BrokenPipe)) };
        let count = piece.len().min(buffer.len());
        buffer[..count].copy_from_slice(&piece[..count]);
        if count < piece.len() {
            pieces.push_front(piece.split_off(count));
        }
        Ok(count)
    }
}

fn all(pieces: &[&[u8]], most: usize) -> (Vec<String>, NoLine) {
    let source = Pieces::new(pieces);
    let mut lines = Lines::new(most);
    let mut got = Vec::new();
    loop {
        match lines.next(&source, None) {
            Ok(line) => got.push(line),
            Err(why) => return (got, why),
        }
    }
}

#[test]
fn lines_are_the_same_however_they_are_cut() {
    let text = "hello first\r\n\ndone 1 0 Zoë\nhalf".as_bytes();
    for size in 1..=text.len() {
        let pieces: Vec<&[u8]> = text.chunks(size).collect();
        let (lines, why) = all(&pieces, 100);
        assert_eq!(lines, ["hello first", "", "done 1 0 Zoë"], "in pieces of {size}");
        assert_eq!(why, NoLine::Gone, "half a line is none");
    }
    // A read that brought nothing is not the end.
    assert_eq!(all(&[b"a", b"", b"b\n"], 10).0, ["ab"]);
    assert_eq!(all(&[b"\xff\n"], 10).0, ["\u{fffd}"]);
}

#[test]
fn a_line_over_its_most_ends_it() {
    assert_eq!(all(&[b"12345\n12345\r\n"], 5), (vec!["12345".to_owned(); 2], NoLine::Gone));
    assert_eq!(all(&[b"12345\n123456\n"], 5), (vec!["12345".to_owned()], NoLine::TooLong));
    assert_eq!(all(&[b"12345", b"6"], 5), (vec![], NoLine::TooLong));
    assert_eq!(all(&[b"12345\r", b"6\n"], 5), (vec![], NoLine::TooLong));
    // Nothing past the most is even asked for.
    let source = Pieces::new(&[&[b'x'; 5000]]);
    assert_eq!(Lines::new(256).next(&source, None), Err(NoLine::TooLong));
    assert_eq!((source.reads.get(), source.most_room.get()), (1, 258));
}

#[test]
fn a_most_can_be_raised_after_the_first_line() {
    let source = Pieces::new(&[b"hello first\ndone 1 0 ", &[b'A'; 400], b"\n"]);
    let mut lines = Lines::new(20);
    assert_eq!(lines.next(&source, None).as_deref(), Ok("hello first"));
    lines.allow(1000);
    assert_eq!(lines.next(&source, None).map(|line| line.len()), Ok(409));
}

/// A client that sends a byte now and then has no more time than one that sends nothing.
#[test]
fn the_deadline_is_for_the_whole_line() {
    let mut source = Pieces::new(&[b"x".as_slice(); 1000]);
    source.slowness = Duration::from_millis(5);
    let since = Instant::now();
    let line = Lines::new(5000).next(&source, Some(since + Duration::from_millis(60)));
    assert_eq!(line, Err(NoLine::Late));
    assert!(since.elapsed() < Duration::from_secs(2), "{:?}", since.elapsed());
}
