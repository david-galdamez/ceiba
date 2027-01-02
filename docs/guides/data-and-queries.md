# Data and queries

This guide shows what a document can hold, and how to find, change and index
documents. It goes on from the [getting started guide](getting-started.md).

Most examples use one model, `books`, which the first block creates. Three
sections make a small model of their own. In the output, `<uuid>` stands for any
id. In a command, paste the last id that Ceiba printed.

```ceiba
$ create-model books
OK
$ insert books {"title": "Dune", "author": "Frank Herbert", "year": 1965, "price": 9.5, "tags": ["sci-fi", "classic"]}
<uuid>
$ insert books {"title": "Emma", "author": "Jane Austen", "year": 1815, "price": 4.5, "tags": ["classic"]}
<uuid>
$ insert books {"title": "Neuromancer", "author": "William Gibson", "year": 1984, "price": 7.25, "tags": ["sci-fi"]}
<uuid>
$ insert books {"title": "Pale Fire", "author": "Vladimir Nabokov", "year": null, "price": 8, "tags": ["classic"]}
<uuid>
$ insert books {"title": "Untitled draft", "tags": []}
<uuid>
```

`Pale Fire` has `"year": null`. The last book has no `year`, `price` or
`author`: those fields are missing.

## Document types

Every value has one of these types. The last column shows how `scan`, `query`
and `find` print it.

| Type       | Description                          | JSON output                          |
|------------|--------------------------------------|--------------------------------------|
| `null`     | Absence of value                     | `null`                               |
| `bool`     | `true` / `false`                     | `true` / `false`                     |
| `int64`    | 64-bit signed integer                | number                               |
| `float64`  | 64-bit IEEE 754 floating point       | number; non-finite as `{"$float":"NaN"}`, `"Infinity"` or `"-Infinity"` |
| `string`   | UTF-8 text                           | string                               |
| `binary`   | Raw bytes                            | `{"$binary":"<hex>"}`                |
| `array`    | Ordered list of values               | array                                |
| `object`   | Nested document                      | object                               |
| `uuid`     | 128-bit identifier (used for `_id`)  | `{"$uuid":"..."}`                    |
| `datetime` | `i64` ms since the Unix epoch        | `{"$date":ms}`                       |

A whole number that fits in 64 bits is an `int64`. A number with a dot or an
exponent is a `float64`, so `2.0` stays a float. A bigger integer becomes a
`float64`, and may be rounded.

The `readings` model below has one of each special value:

```ceiba
$ create-model readings
OK
$ insert readings {"taken": {"$date": 1700000000000}, "sensor": {"$uuid": "0190c0de-0000-7000-8000-000000000000"}, "raw": {"$binary": "00ff"}, "temp": {"$float": "NaN"}, "count": 2, "gain": 2.0, "big": 9223372036854775808}
<uuid>
$ find readings <uuid>
{"_id":{"$uuid":"<uuid>"},"big":9.223372036854776e18,"count":2,"gain":2.0,"raw":{"$binary":"00ff"},"sensor":{"$uuid":"<uuid>"},"taken":{"$date":1700000000000},"temp":{"$float":"NaN"}}
```

Extended forms such as `$uuid` are read on input and written on output. A
value copied from the output works in a filter as it is:

```ceiba
$ query readings {"sensor": {"$uuid": "0190c0de-0000-7000-8000-000000000000"}} {"count": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"count":2}
```

`insert` and `replace` make the `_id` themselves. If the input has an `_id`,
Ceiba refuses it with `Duplicate key`, even when the id is new. So a line of
`scan` output cannot go back into `insert` as it is. Remove the `_id` first:

```ceiba
$ query books {"title": "Untitled draft"} {"title": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Untitled draft"}
$ insert books {"_id": {"$uuid": "<uuid>"}, "title": "Untitled draft"}
Document error: Duplicate key
```

## Queries

`query` prints the documents that match a filter. A filter is a JSON object.
Each key is a field path or a logical operator. Each value is a plain value, or
an object of operators:

```ceiba
$ query books {"tags": "classic"} {"title": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Dune"}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Emma"}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Pale Fire"}
```

A plain value means equal. A field that holds an array matches when one element
is equal, so `"tags": "classic"` matches three books. All fields must match.

These are the operators:

| Operator              | Meaning                                                    |
|-----------------------|------------------------------------------------------------|
| `$eq`                 | Equal.                                                     |
| `$ne`                 | Not equal.                                                 |
| `$gt`, `$gte`         | Greater than; greater than or equal.                       |
| `$lt`, `$lte`         | Less than; less than or equal.                             |
| `$in`                 | Equal to one of the values in the list.                    |
| `$nin`                | Equal to none of the values in the list.                   |
| `$exists`             | `true` when the field is present, `false` when it is not.  |
| `$type`               | The value, or an element of it, has one of the type names. |
| `$not`                | True when the operators inside it do not all hold.         |
| `$and`, `$or`, `$nor` | All, any, or none of the filters in the list.              |

Paths use dots, such as `tags.0`. After an array, a name reaches the object
elements one level down. Arrays inside arrays are not entered.

A missing field and a null field both match `null`. `$exists` tells them apart:

```ceiba
$ query books {"year": null} {"title": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Pale Fire"}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Untitled draft"}
$ query books {"year": {"$exists": true}} {"title": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Dune"}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Emma"}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Neuromancer"}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Pale Fire"}
```

A range operator with a number, a text or a date never matches null or a missing
field:

```ceiba
$ query books {"year": {"$gt": 1900}} {"title": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Dune"}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Neuromancer"}
```

Numbers compare by value, so `2` matches `2.0`. Values of other types never
match a range operator. Here, a text value matches no number:

```ceiba
$ query books {"year": {"$gt": "a"}} {"title": 1}
```

`query` takes the options `skip N`, `limit N` and `reverse`. `skip` drops the
first N matches, `limit` stops after N, and `reverse` walks the documents
backwards:

```ceiba
$ query books {} {"title": 1} skip 1 limit 2
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Emma"}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Neuromancer"}
$ query books {} {"title": 1} reverse limit 2
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Untitled draft"}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Pale Fire"}
```

`query` returns matches in `_id` order, or in index order when an index is used
(see [Indexes](#indexes)). It has no sort. Use [aggregate](#aggregation) for
that.

An `_id` is a UUID v7. It starts with the time in milliseconds. Two documents
made in the same millisecond can be out of order.

## Projections

A projection names the fields to return. Use `1` to keep fields, or `0` to
remove them. Do not mix the two. `_id` is kept unless you write `"_id": 0`:

```ceiba
$ query books {"tags": "classic"} {"title": 1, "year": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Dune","year":1965}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Emma","year":1815}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Pale Fire","year":null}
$ query books {"tags": "classic"} {"author": 0, "tags": 0, "_id": 0}
{"price":9.5,"title":"Dune","year":1965}
{"price":4.5,"title":"Emma","year":1815}
{"price":8,"title":"Pale Fire","year":null}
```

Mixing inclusion and exclusion is an error:

```ceiba
$ query books {} {"title": 1, "year": 0}
Query error: Invalid projection at 'year': mixes inclusion and exclusion
```

## Updates

An update changes some fields. It is a JSON object with one or more of these
operators. Each key is a dotted path:

- `$set` sets a field. Missing parent objects are created.
- `$unset` removes a field.
- `$inc` adds a number to a field. A missing field starts with the increment.

```ceiba
$ update-one books {"title": "Emma"} {"$set": {"publisher.city": "London"}, "$unset": {"price": 1}, "$inc": {"visits": 1}}
matched=1 modified=1
$ query books {"title": "Emma"} {"publisher": 1, "price": 1, "visits": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"publisher":{"city":"London"},"visits":1}
```

`update-one` changes the first match and `update-many` changes every match. Both
print `matched` and `modified`. A document the update leaves as it is counts as
matched, but is not written. An update never inserts.

```ceiba
$ update-many books {"title": "Emma"} {"$set": {"year": 1815}}
matched=1 modified=0
$ update-one books {"title": "Nobody"} {"$set": {"year": 1}}
matched=0 modified=0
```

`update-many` and `delete-many` are all or nothing. In this example, Dune
is read first, so it changes before `Pale Fire` fails. `$inc` needs a number,
and the null year of `Pale Fire` is not one. Dune keeps its year:

```ceiba
$ update-many books {"year": {"$exists": true}} {"$inc": {"year": 1}}
Query error: Type mismatch at 'year': $inc target must be a number
$ query books {"title": "Dune"} {"year": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"year":1965}
```

These updates are refused:

```ceiba
$ update-one books {"title": "Emma"} {"$set": {"_id": 1}}
Query error: The _id field cannot be changed
$ update-one books {"title": "Emma"} {"$push": {"tags": "new"}}
Query error: Invalid update at '$push': unknown update operator
$ update-one books {"title": "Emma"} {"title": "Emma 2"}
Query error: Invalid update at 'title': use replace for a whole document
$ update-one books {"title": "Dune"} {"$set": {"title.short": "x"}}
Query error: Type mismatch at 'title.short': path goes through a non-object
```

Only `$set`, `$unset` and `$inc` exist. Paths go through objects only, not
arrays. A changed document must also pass the schema (see
[Validation](#validation)).

## Validation

A model can have a schema. Ceiba sets it when the model is created, and it
cannot change later. Every insert, replace and changing update is checked
against it. The schema is a small subset of JSON Schema:

- `type`: one type name, or a list such as `["string", "null"]`. The names are
  the ten in [Document types](#document-types).
- `required`: field names that must exist. A field set to `null` exists.
- `properties`: a schema for each named field. Nest them for nested objects.
- `additionalProperties`: `false` refuses fields that are not in `properties`.
- `items`: a schema for each element of an array.

The root type must be `object`. `_id` is always allowed, and cannot appear in
the root `properties` or `required`. Unknown type names and keywords, such as
`minLength`, are refused when the model is created. A schema is read as plain
JSON. Ranges, enums, patterns and lengths are not supported.

This example uses a small model, `members`:

```ceiba
$ create-model members {"type":"object","required":["name"],"properties":{"name":{"type":"string"},"age":{"type":["int64","null"]}},"additionalProperties":false}
OK
$ insert members {"name": "Ada", "age": 36}
<uuid>
$ insert members {"name": "Bob", "age": "old"}
Catalog error: Document does not match the schema at 'age': type does not match
$ insert members {"age": 1}
Catalog error: Document does not match the schema at 'name': required field is missing
$ insert members {"name": "Cy", "nick": "c"}
Catalog error: Document does not match the schema at 'nick': additional property not allowed
$ update-many members {"name": "Ada"} {"$set": {"age": "old"}}
Query error: Document does not match the schema at 'age': type does not match
```

## Indexes

An index keeps the values of one or more fields in order, so a filter can read
fewer documents. Give the fields as a JSON array of paths. Add `unique` at the
end to refuse duplicate values:

```ceiba
$ create-index books by_year '["year"]'
OK
$ create-index books by_author_year '["author","year"]'
OK
$ indexes books
by_year ["year"] non-unique
by_author_year ["author","year"] non-unique
$ create-index books by_year_unique '["year"]' unique
Catalog error: Duplicate key in a unique index
```

The last command fails: `Pale Fire` and `Untitled draft` both have a null year
in the index. A failed `create-index` leaves no index behind.

A missing field counts as null in an index. So two documents without an indexed
field have the same key, and a unique index refuses the second. Ceiba has no
sparse index. This example uses a small model, `people`:

```ceiba
$ create-model people
OK
$ create-index people by_email '["email"]' unique
OK
$ insert people {"name": "Ada", "email": "ada@example.com"}
<uuid>
$ insert people {"name": "Bob"}
<uuid>
$ insert people {"name": "Cy"}
Catalog error: Duplicate key in a unique index
$ insert people {"name": "Eve", "email": ["eve@example.com"]}
Catalog error: Indexed field is an array
$ query people {"email": null} {"name": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"name":"Bob"}
```

An indexed path cannot hold an array: an insert or update that adds one is
refused, and so is a `create-index` over an existing array. A value too long for
one index key is refused with `Index key is too large`.

`explain` prints the plan that `query` and `count` use, without reading
documents. There are four kinds of plan:

| Plan                                    | Meaning                                       |
|-----------------------------------------|-----------------------------------------------|
| `IdLookup <uuid>`                       | Read one document by its `_id`.               |
| `IdRange lower ..., upper ...`          | Read the documents with an `_id` in a range.  |
| `IndexScan <name> lower ..., upper ...` | Read the entries of one index in a range.     |
| `CollectionScan`                        | Read every document.                          |

The bounds of an `IndexScan` are hex index keys. You can ignore them.

```ceiba
$ explain books {"year": 1965}
IndexScan by_year lower >= 0x0201c09eb400000000000000, upper < 0x0201c09eb400000000000001
$ explain books {"_id": {"$uuid": "<uuid>"}}
IdLookup <uuid>
```

The planner takes the first of these that fits the filter:

1. An equal `_id`.
2. A unique index with an equal value for each of its fields.
3. The index with the longest run of equal fields from its start. A range
   (`$gt`, `$gte`, `$lt` or `$lte`) can follow the equal fields, or stand alone
   on the first field.
4. A range of `_id`.
5. A `CollectionScan`.

A filter on the second field alone cannot use a compound index. The index only
narrows the candidates: Ceiba still checks the whole filter on each document.

A clause with `$in`, `$ne`, `$nin`, `$exists`, `$type` or `$not` cannot narrow
the search, and neither can a clause under a top-level `$or`, `$and` or `$nor`.
Other clauses in the same filter still can:

```ceiba
$ explain books {"year": {"$in": [1815, 1965]}}
CollectionScan
$ explain books {"$or": [{"year": 1815}, {"year": 1965}]}
CollectionScan
$ explain books {"year": 1965, "price": {"$in": [9.5]}}
IndexScan by_year lower >= 0x0201c09eb400000000000000, upper < 0x0201c09eb400000000000001
```

## Aggregation

`aggregate` runs a pipeline: a JSON array of stages. Each stage is an object
with one key. The stages run in order, and each one gets the output of the stage
before it.

| Stage      | What it does                                                |
|------------|-------------------------------------------------------------|
| `$match`   | Keeps the documents that match a filter.                    |
| `$project` | Keeps or removes fields, with the rules of a projection.    |
| `$sort`    | Orders the documents.                                       |
| `$skip`    | Drops the first N documents.                                |
| `$limit`   | Keeps at most N documents.                                  |
| `$count`   | Gives one document with the count, or none if it is zero.   |
| `$group`   | Makes one document for each distinct `_id` value.           |

In `$group`, `_id` is an expression, such as `"$author"`. Every other field is
an accumulator: `$count` (its argument is `{}`), `$sum`, `$avg`, `$min` or
`$max`. `$sum` and `$avg` skip values that are not numbers. `$min` and `$max`
skip null and missing fields.

```ceiba
$ aggregate books [{"$match": {"year": {"$gt": 1900}}}, {"$group": {"_id": null, "n": {"$count": {}}, "avg": {"$avg": "$price"}}}]
{"_id":null,"avg":8.375,"n":2}
$ aggregate books [{"$group": {"_id": "$author", "n": {"$count": {}}}}]
{"_id":null,"n":1}
{"_id":"Frank Herbert","n":1}
{"_id":"Jane Austen","n":1}
{"_id":"Vladimir Nabokov","n":1}
{"_id":"William Gibson","n":1}
```

`$group` returns one document per `_id`, in `_id` order. A missing field gives
a null `_id`.

`$sort` takes `1` for ascending and `-1` for descending. With one key, use an
object. With several keys, use an array of objects, in priority order:

```ceiba
$ aggregate books [{"$sort": {"year": -1}}, {"$project": {"title": 1, "year": 1, "_id": 0}}]
{"title":"Neuromancer","year":1984}
{"title":"Dune","year":1965}
{"title":"Emma","year":1815}
{"title":"Untitled draft"}
{"title":"Pale Fire","year":null}
$ aggregate books [{"$sort": [{"year": -1}, {"title": 1}]}, {"$project": {"title": 1, "_id": 0}}]
{"title":"Neuromancer"}
{"title":"Dune"}
{"title":"Emma"}
{"title":"Pale Fire"}
{"title":"Untitled draft"}
$ aggregate books [{"$sort": {"year": 1}}, {"$project": {"title": 1, "_id": 0}}]
{"title":"Pale Fire"}
{"title":"Untitled draft"}
{"title":"Emma"}
{"title":"Dune"}
{"title":"Neuromancer"}
```

Values of different types sort in one fixed order: null, numbers, strings,
objects, arrays, binary, uuids, booleans, dates. So a null year sorts first.
Do not rely on the order of documents with equal keys: an index can change it.

Only the start of a pipeline can use an index: a `$match`, or a `$sort` that
comes first or right after that `$match`. A `$sort` uses an index when the index
starts with its fields and all the keys go the same way. After a `$match` that
uses an index, it must be that same index. A `$sort` by `_id` needs no index
when Ceiba reads the documents in `_id` order. `explain` shows only the plan for
reading the input:

```ceiba
$ aggregate books [{"$sort": {"year": 1}}] explain
IndexScan by_year lower unbounded, upper unbounded
$ aggregate books [{"$match": {"year": {"$gt": 1900}}}, {"$sort": {"year": 1}}] explain
IndexScan by_year lower >= 0x0201c09db000000000000001, upper < 0x03
```

A `$sort` that does not use an index keeps its whole input in memory. `$group`
keeps only its groups. Each can hold up to 100 MiB. More fails with
`exceeded the memory limit`.

## Differences from MongoDB

These are the differences this guide checks. The list is not complete.

- `$regex`, `$elemMatch` and `$expr` are refused in a filter, and `$unwind` in a
  pipeline. Updates have only `$set`, `$unset` and `$inc`.
- `query` has no sort. Use `aggregate`.
- `$group` returns its groups in `_id` order. A field reference such as
  `"$tags"` gives the whole array as `_id`. It does not split the array.
- `$sort` with several keys needs the array form. An object with two keys is
  refused.
- An update never inserts a document. There is no upsert.
- There is no sparse index. A missing field counts as null, and an array on an
  indexed path is refused.
- `_id` is a UUID v7, written with `$uuid`.
