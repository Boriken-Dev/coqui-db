// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A vector column: how many numbers it holds, the distance it is searched by, its bytes, and
//! the one distance computation every store's answer comes from.

/// The bytes one number of a vector takes: a little-endian `f32`.
pub(crate) const NUMBER: usize = 4;

/// The lanes a sum over a vector is kept in: a fixed number, so the order of the additions, and
/// with it the answer's last bit, is the same on every machine.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
const LANES: usize = 8;

/// How far apart two vectors are, which a vector column declares and
/// [`Nearest`](super::Nearest) answers by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Distance {
    /// One less the cosine of the angle between them: 0 for one direction, 1 for a right angle,
    /// 2 for opposite directions, whatever their lengths. A vector of zeros has no direction,
    /// so a column of this distance refuses one.
    Cosine,
}

/// What a vector column holds: a fixed count of 32-bit floating-point numbers, and the distance
/// it is searched by. See [`Table::vector`](super::Table::vector).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vector {
    length: usize,
    distance: Distance,
}

impl Vector {
    /// The most numbers a vector holds: 65,536, which is 256 KiB in every row. Either store
    /// keeps a longer value; the limit is on the row, which is written whole and whose vector
    /// is read whole for each distance.
    pub const LONGEST: usize = 65_536;

    /// A vector of `length` numbers searched by `distance`. A length of 0 or over
    /// [`LONGEST`](Self::LONGEST) is refused when the table is checked (`Usage`).
    #[must_use]
    pub const fn new(length: usize, distance: Distance) -> Self {
        Self { length, distance }
    }

    /// How many numbers it holds.
    #[must_use]
    pub const fn length(&self) -> usize {
        self.length
    }

    /// The distance it is searched by.
    #[must_use]
    pub const fn distance(&self) -> Distance {
        self.distance
    }

    /// How many bytes it takes in its column.
    pub(crate) const fn bytes(&self) -> usize {
        self.length * NUMBER
    }

    /// Why `numbers` is no vector of this kind, if it is not: another count, a number that is
    /// not finite, or zeros where the distance needs a direction.
    pub(crate) fn refuses(&self, numbers: &[f32]) -> Option<String> {
        if numbers.len() != self.length {
            return Some(format!(
                "holds {} numbers where its vectors hold {}",
                numbers.len(),
                self.length
            ));
        }
        if let Some(at) = numbers.iter().position(|number| !number.is_finite()) {
            return Some(format!("holds a number that is not finite, at {at}"));
        }
        match self.distance {
            Distance::Cosine => numbers.iter().all(|number| *number == 0.0).then(|| {
                "holds only zeros, which have no direction for a cosine distance".to_owned()
            }),
        }
    }
}

/// `numbers` as a vector column keeps them.
pub(crate) fn to_bytes(numbers: &[f32]) -> Vec<u8> {
    numbers
        .iter()
        .flat_map(|number| number.to_le_bytes())
        .collect()
}

/// The numbers a vector column keeps as `bytes`, or why they are no vector of the kind
/// `vector`: SQL can write what a record never does.
pub(crate) fn from_bytes(
    bytes: &[u8],
    vector: Vector,
) -> core::result::Result<&[[u8; NUMBER]], String> {
    let (numbers, _) = bytes.as_chunks::<NUMBER>();
    if bytes.len() != vector.bytes() {
        return Err(format!(
            "holds {} bytes where a vector of {} numbers takes {}",
            bytes.len(),
            vector.length,
            vector.bytes()
        ));
    }
    match numbers.iter().position(|number| !read(*number).is_finite()) {
        Some(at) => Err(format!("holds a number that is not finite, at {at}")),
        None => Ok(numbers),
    }
}

/// The number kept as `bytes`.
pub(crate) fn read(bytes: [u8; NUMBER]) -> f32 {
    f32::from_le_bytes(bytes)
}

/// A vector asked about, ready to be compared with stored ones.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) struct Asked {
    vector: Vector,
    numbers: Vec<f32>,
    /// The square root of the sum of its squares.
    norm: f64,
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
impl Asked {
    /// `numbers`, which `vector` does not [refuse](Vector::refuses).
    pub(crate) fn new(numbers: &[f32], vector: Vector) -> Self {
        let (_, squares) = sums(&to_bytes(numbers), numbers);
        Self {
            vector,
            numbers: numbers.to_vec(),
            norm: squares.sqrt(),
        }
    }

    /// The distance of the vector stored as `row`, or why it is not one: what SQL wrote there.
    pub(crate) fn distance(&self, row: &[u8]) -> core::result::Result<f64, String> {
        if row.len() != self.vector.bytes() {
            return Err(from_bytes(row, self.vector).err().unwrap_or_default());
        }
        match self.vector.distance {
            Distance::Cosine => {
                let (dot, squares) = sums(row, &self.numbers);
                // The squares of finite `f32`s neither overflow nor vanish in an `f64`, so any
                // other sum is of a stored vector that holds only zeros or one not finite.
                if !(squares.is_finite() && squares > 0.0) {
                    return Err(from_bytes(row, self.vector).err().unwrap_or_else(|| {
                        "holds only zeros, which have no direction for a cosine distance".to_owned()
                    }));
                }
                // Rounding takes one direction a little under 0, and opposite ones over 2.
                Ok((1.0 - dot / (squares.sqrt() * self.norm)).clamp(0.0, 2.0))
            }
        }
    }
}

/// The sum of the products of `row`'s numbers and `asked`'s, and of the squares of `row`'s.
///
/// Each product is rounded, then added, never fused, and the lanes are added in one order, so
/// the bits are the same on every platform; the compiler may still use vector registers.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn sums(row: &[u8], asked: &[f32]) -> (f64, f64) {
    let mut dot = [0.0f64; LANES];
    let mut squares = [0.0f64; LANES];
    let (rows, rows_left) = row.as_chunks::<NUMBER>().0.as_chunks::<LANES>();
    let (askeds, askeds_left) = asked.as_chunks::<LANES>();
    for (row, asked) in rows.iter().zip(askeds) {
        for lane in 0..LANES {
            let number = f64::from(read(row[lane]));
            dot[lane] += number * f64::from(asked[lane]);
            squares[lane] += number * number;
        }
    }
    for (lane, (row, asked)) in rows_left.iter().zip(askeds_left).enumerate() {
        let number = f64::from(read(*row));
        dot[lane] += number * f64::from(*asked);
        squares[lane] += number * number;
    }
    let total = |lanes: [f64; LANES]| lanes.into_iter().fold(0.0, |sum, lane| sum + lane);
    (total(dot), total(squares))
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREE: Vector = Vector::new(3, Distance::Cosine);

    #[test]
    fn numbers_keep_their_bits_as_bytes() {
        let numbers = [1.5f32, -0.0, f32::MIN_POSITIVE, 1e-45, f32::MAX, 0.1];
        let bytes = to_bytes(&numbers);
        assert_eq!(&bytes[..4], &[0, 0, 0xc0, 0x3f], "little-endian");
        let vector = Vector::new(numbers.len(), Distance::Cosine);
        let back: Vec<u32> = from_bytes(&bytes, vector)
            .unwrap()
            .iter()
            .map(|number| read(*number).to_bits())
            .collect();
        assert_eq!(back, numbers.map(f32::to_bits));
    }

    #[test]
    fn a_vector_refuses_another_count_what_is_not_finite_and_zeros() {
        assert_eq!(THREE.refuses(&[1.0, 0.0, 0.0]), None);
        for (numbers, why) in [
            (vec![1.0, 2.0], "holds 2 numbers where its vectors hold 3"),
            (vec![1.0, f32::NAN, 2.0], "not finite, at 1"),
            (vec![f32::INFINITY, 1.0, 2.0], "not finite, at 0"),
            (vec![0.0, -0.0, 0.0], "only zeros"),
        ] {
            let refused = THREE.refuses(&numbers).expect("refused");
            assert!(refused.contains(why), "{refused}");
        }
    }

    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    #[test]
    fn a_distance_is_the_same_bits_on_every_platform() {
        // Two and a half times the lanes, so the lanes and what is left over both count.
        let row: Vec<f32> = (0u8..20)
            .map(|at| 0.1 * f32::from(at) - 0.73 + f32::from(at % 3))
            .collect();
        let asked: Vec<f32> = (0u8..20)
            .map(|at| 1.0 / (1.0 + f32::from(at)) - 0.2)
            .collect();
        let vector = Vector::new(20, Distance::Cosine);
        let distance = Asked::new(&asked, vector)
            .distance(&to_bytes(&row))
            .unwrap();
        // Worked out by another program with the same steps; the sums taken exactly differ from
        // it by one unit in the last place.
        assert_eq!(distance.to_bits(), 0x3ff6_f4a6_aa07_7a15, "{distance:?}");
    }

    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    #[test]
    fn a_cosine_distance_stays_within_its_ends() {
        for count in 1..40u8 {
            let numbers: Vec<f32> = (0..count).map(|at| 0.3 + 0.7 * f32::from(at)).collect();
            let opposite: Vec<f32> = numbers.iter().map(|number| -2.5 * number).collect();
            let asked = Asked::new(&numbers, Vector::new(count.into(), Distance::Cosine));
            let same = asked.distance(&to_bytes(&numbers)).unwrap();
            assert!((0.0..1e-15).contains(&same), "{count}: {same:?}");
            let far = asked.distance(&to_bytes(&opposite)).unwrap();
            assert!((2.0 - 1e-15..=2.0).contains(&far), "{count}: {far:?}");
        }
    }

    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    #[test]
    fn the_least_and_greatest_numbers_neither_vanish_nor_overflow() {
        let vector = Vector::new(2, Distance::Cosine);
        for number in [1e-45f32, f32::MAX] {
            let asked = Asked::new(&[number, 0.0], vector);
            assert_eq!(asked.distance(&to_bytes(&[number, 0.0])), Ok(0.0));
            assert_eq!(asked.distance(&to_bytes(&[0.0, number])), Ok(1.0));
        }
    }

    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    #[test]
    fn a_stored_value_that_is_no_vector_is_refused_not_ranked() {
        let asked = Asked::new(&[1.0, 2.0, 3.0], THREE);
        for (bytes, why) in [
            (vec![1, 2, 3], "holds 3 bytes"),
            (to_bytes(&[0.0; 3]), "only zeros"),
            (to_bytes(&[1.0, f32::NAN, 0.0]), "not finite, at 1"),
            (to_bytes(&[f32::INFINITY, 1.0, 0.0]), "not finite, at 0"),
        ] {
            let refused = asked.distance(&bytes).expect_err("refused");
            assert!(refused.contains(why), "{refused}");
        }
    }
}
