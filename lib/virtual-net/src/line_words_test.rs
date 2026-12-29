use super::*;

fn examples(side: &str) -> Vec<(Vec<&'static str>, Vec<u8>)> {
    let lines = include_str!("line_words.txt").lines();
    let found: Vec<_> = lines
        .filter_map(|line| line.split_once(" = "))
        .filter_map(|(words, bytes)| {
            let words: Vec<&str> = words.split(' ').collect();
            let digits = bytes.replace(' ', "");
            let bytes = (0..digits.len()).step_by(2);
            let bytes = bytes.map(|at| u8::from_str_radix(&digits[at..at + 2], 16).unwrap());
            (words[0] == side).then(|| (words[1..].to_vec(), bytes.collect()))
        })
        .collect();
    assert!(!found.is_empty(), "no example of {side}");
    found
}

#[test]
fn the_engine_says_what_the_examples_show() {
    assert_eq!(examples("both"), [(vec!["hello"], HELLO.to_vec())]);
    for (words, bytes) in examples("engine") {
        let number = words[1].parse().unwrap();
        let place = || (words[2].to_string(), words[3].parse().unwrap());
        let said = match words[0] {
            "connect" => {
                let (host, port) = place();
                Question::Connect { number, host, port }
            }
            "take" => {
                let (host, port) = place();
                Question::Take { number, host, port }
            }
            "listens" => Question::Listens { taken: number },
            "frees" => Question::Frees { taken: number },
            other => panic!("{other}"),
        };
        assert_eq!(said.to_bytes(), Some(bytes), "{words:?}");
    }
    let host = "a".repeat(LONGEST_HOST + 1);
    let long = Question::Connect {
        number: 1,
        host,
        port: 1,
    };
    assert_eq!(long.to_bytes(), None);
}

#[test]
fn the_engine_understands_what_the_examples_show_and_nothing_else() {
    let whys = [
        "refused",
        "port-in-use",
        "timed-out",
        "name-not-known",
        "too-many",
    ];
    for (words, bytes) in examples("runner") {
        let number = words[1].parse().unwrap();
        let said = match words[0] {
            "here" => Answer::Here { number },
            "taken" => Answer::Taken {
                number,
                port: words[2].parse().unwrap(),
            },
            "visit" => Answer::Visit { taken: number },
            "no" => {
                let place = whys.iter().position(|why| *why == words[2]).unwrap();
                Answer::No {
                    number,
                    why: No::ALL[place],
                }
            }
            other => panic!("{other}"),
        };
        assert_eq!(
            Answer::from_bytes(bytes.try_into().unwrap()),
            Some(said),
            "{words:?}"
        );
    }
    for wrong in [
        [0, 0, 0, 1, 0, 0, 0, 0],
        [0, 0, 0, 1, 5, 0, 0, 0],
        [0, 0, 0, 1, 1, 1, 0, 0],
        [0, 0, 0, 1, 1, 0, 0, 1],
        [0, 0, 0, 1, 2, 0, 0, 0],
        [0, 0, 0, 1, 4, 0, 0, 0],
        [0, 0, 0, 1, 4, 6, 0, 0],
        HELLO,
    ] {
        assert_eq!(Answer::from_bytes(wrong), None, "{wrong:?}");
    }
}
