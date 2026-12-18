//! British spellings and their American forms.
//!
//! Aspell's American dictionary already rejects British spellings; this names the
//! American form so the squiggle can say "British spelling" and offer it first. The
//! rules cover the regular differences (colour, organise, analyse, centre, licence,
//! travelled, catalogue, anaemia); a short list covers the rest. Each candidate is
//! only used when the dictionary knows it.

/// Words that follow no rule.
const PAIRS: &[(&str, &str)] = &[
    ("grey", "gray"),
    ("greys", "grays"),
    ("greyish", "grayish"),
    ("aluminium", "aluminum"),
    ("programme", "program"),
    ("programmes", "programs"),
    ("cheque", "check"),
    ("cheques", "checks"),
    ("tyre", "tire"),
    ("tyres", "tires"),
    ("plough", "plow"),
    ("sceptic", "skeptic"),
    ("sceptical", "skeptical"),
    ("scepticism", "skepticism"),
    ("manoeuvre", "maneuver"),
    ("manoeuvres", "maneuvers"),
    ("aeroplane", "airplane"),
    ("ageing", "aging"),
    ("judgement", "judgment"),
    ("fulfil", "fulfill"),
    ("fulfils", "fulfills"),
    ("fulfilment", "fulfillment"),
    ("enrol", "enroll"),
    ("enrols", "enrolls"),
    ("enrolment", "enrollment"),
    ("skilful", "skillful"),
    ("wilful", "willful"),
    ("instil", "instill"),
    ("distil", "distill"),
    ("kerb", "curb"),
    ("pyjamas", "pajamas"),
    ("mould", "mold"),
    ("moulds", "molds"),
    ("moult", "molt"),
    ("smoulder", "smolder"),
    ("storey", "story"),
    ("draught", "draft"),
    ("draughts", "drafts"),
    ("gaol", "jail"),
    ("whilst", "while"),
    ("amongst", "among"),
    ("artefact", "artifact"),
    ("artefacts", "artifacts"),
    ("sulphur", "sulfur"),
    ("practise", "practice"),
    ("analogue", "analog"),
    ("catalogue", "catalog"),
    ("dialogue", "dialog"),
    ("modelling", "modeling"),
    ("modelled", "modeled"),
    ("labelled", "labeled"),
    ("labelling", "labeling"),
];

/// American forms a (lower or capitalized) British spelling might have, most likely
/// first. Not checked against the dictionary here.
pub fn american_candidates(word: &str) -> Vec<String> {
    let lower = word.to_lowercase();
    let cap = word.chars().next().is_some_and(char::is_uppercase);
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: String| {
        if s != lower && !out.contains(&s) {
            out.push(s);
        }
    };
    if let Some((_, us)) = PAIRS.iter().find(|(gb, _)| *gb == lower) {
        push(us.to_string());
    }
    // colour, behaviour, favourite, honourable
    if lower.len() > 4 {
        if let Some(i) = lower[1..].find("our").map(|i| i + 1) {
            push(format!("{}or{}", &lower[..i], &lower[i + 3..]));
        }
    }
    // organise, organisation, analyse
    for (gb, us) in [
        ("isation", "ization"),
        ("isations", "izations"),
        ("ise", "ize"),
        ("ised", "ized"),
        ("ises", "izes"),
        ("ising", "izing"),
        ("iser", "izer"),
        ("isers", "izers"),
        ("yse", "yze"),
        ("ysed", "yzed"),
        ("yses", "yzes"),
        ("ysing", "yzing"),
        ("ysers", "yzers"),
        // centre, metres, centred
        ("tre", "ter"),
        ("tres", "ters"),
        ("tred", "tered"),
        ("bre", "ber"),
        ("bres", "bers"),
        // licence, defence
        ("ence", "ense"),
        ("ences", "enses"),
        // travelled, modelling, cancelled
        ("lled", "led"),
        ("lling", "ling"),
        ("ller", "ler"),
        ("llers", "lers"),
        // catalogue
        ("ogue", "og"),
        ("ogues", "ogs"),
    ] {
        if let Some(stem) = lower.strip_suffix(gb) {
            if stem.len() >= 2 {
                push(format!("{stem}{us}"));
            }
        }
    }
    // anaemia, oestrogen, paediatric
    for (gb, us) in [("ae", "e"), ("oe", "e")] {
        if let Some(i) = lower.find(gb) {
            push(format!("{}{us}{}", &lower[..i], &lower[i + 2..]));
        }
    }
    if cap {
        out.into_iter()
            .map(|s| {
                let mut c = s.chars();
                c.next()
                    .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                    .unwrap_or_default()
            })
            .collect()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::american_candidates as us;

    #[test]
    fn rules() {
        assert_eq!(us("colour")[0], "color");
        assert_eq!(us("Behaviour")[0], "Behavior");
        assert!(us("organisation").contains(&"organization".to_string()));
        assert!(us("analysed").contains(&"analyzed".to_string()));
        assert!(us("centre").contains(&"center".to_string()));
        assert!(us("licence").contains(&"license".to_string()));
        assert!(us("travelled").contains(&"traveled".to_string()));
        assert!(us("anaemia").contains(&"anemia".to_string()));
        assert_eq!(us("grey")[0], "gray");
    }
}
