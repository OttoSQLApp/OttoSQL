use super::super::clause::KnownColumn;
use super::super::complete::Routine;
use super::*;

/// A table's bar, with its definition and the database's own functions read or still to come.
fn known(definition: bool, functions: bool) -> Known {
    let column =
        |name: &str| KnownColumn { name: name.into(), type_name: "text".into(), label: "text".into() };
    let price = Routine {
        label: "zzprice".into(),
        schema: "public".into(),
        name: "zzprice".into(),
        procedure: false,
    };
    let values = if definition { vec![("status".into(), vec!["new".into(), "paid".into()])] } else { vec![] };
    let columns = vec![column("id"), column("status")];
    let known =
        Known::new("orders", columns, values, vec![], functions.then(|| vec![price]), Dialect::Postgres);
    if definition { known } else { known.unsettled() }
}

/// What's offered with `text` typed, as what's known becomes each of `then`.
fn follow(text: &str, then: &[(bool, bool)]) -> Vec<Vec<String>> {
    let mut list = BarList::default();
    let mut all = Vec::new();
    for (i, &(definition, functions)) in then.iter().enumerate() {
        let known = known(definition, functions);
        let id = Id::unique("bar");
        let bar = Bar { id, clause: Clause::Where, known: &known, dialect: Dialect::Postgres };
        list.follow(bar, text, text.len(), i == 0, i == 0);
        let items = list.open.iter().flat_map(|open| &open.offer.items);
        all.push(items.map(|item| item.text.clone()).collect());
    }
    all
}

/// Nor does what arrives late open a list where the cursor went since.
#[test]
fn what_arrives_late_opens_no_list_elsewhere() {
    let text = "status = 5 and zzpr";
    let typed_at = text.len();
    for (moves, comes) in [
        (vec![], vec!["zzprice()"]),
        (vec![typed_at - 2], vec!["zzprice()"]),
        (vec![typed_at - 2, typed_at], vec!["zzprice()"]),
        (vec![3], vec![]),
        (vec![3, typed_at], vec![]),
    ] {
        for (definition, before) in [(true, known(true, false)), (false, known(false, false))] {
            let (mut list, after) = (BarList::default(), known(definition, true));
            let id = Id::unique("bar");
            let bar = |known| Bar { id, clause: Clause::Where, known, dialect: Dialect::Postgres };
            list.follow(bar(&before), text, typed_at, true, true);
            moves.iter().for_each(|&at| list.follow(bar(&before), text, at, false, false));
            assert!(!list.is_open(), "{moves:?}");
            list.follow(bar(&after), text, moves.last().copied().unwrap_or(typed_at), false, false);
            let items = list.open.iter().flat_map(|open| &open.offer.items);
            assert_eq!(items.map(|item| item.text.as_str()).collect::<Vec<_>>(), comes, "{moves:?}");
        }
    }
}

/// What's typed before the functions are read is offered them once they are, in whichever order
/// they and the table's definition come.
#[test]
fn what_arrives_late_opens_the_list() {
    for then in [[(true, false), (true, false), (true, true)], [(false, false), (true, false), (true, true)]]
    {
        let seen = follow("zzpr", &then);
        assert!(seen[0].is_empty() && seen[1].is_empty(), "{seen:?}");
        assert_eq!(seen[2], ["zzprice()"]);
    }
    // Not held back by a definition that's still to come, nor one's values by the functions: a
    // server may never say which it has.
    assert_eq!(follow("zzpr", &[(false, false), (false, true)])[1], ["zzprice()"]);
    let values = follow("status = ", &[(false, false), (true, false)]);
    assert_eq!((values[0].len(), &values[1][..]), (0, &["'new'".to_owned(), "'paid'".to_owned()][..]));
    // Nothing of them fits: nothing opens.
    assert!(follow("yyy", &[(true, false), (true, true)]).iter().all(Vec::is_empty));
}
