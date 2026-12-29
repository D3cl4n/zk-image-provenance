use std::marker::PhantomData;
use ff::PrimeField;
use halo2_proofs::{
    circuit::{Chip, Layouter, AssignedCell, Region, Value},
    plonk::{Advice, Column, ConstraintSystem, Instance, Selector, Expression, VirtualCells, Error},
    poly::Rotation,
};
use crate::prover::number::Number;

// load round constants at compile time using macro
include!("rc_limbs.rs");

// number of variables in the basis
const NB: usize = 17;

// helper function to convert round constant limbs into flat list of field elements
fn get_rcs<F: PrimeField>() -> [F; 80] {
    core::array::from_fn(|i| { // collect all field elements after finished indexing lists of limbs using i
        let mut repr = F::Repr::default(); // type to convert between bytes and field elements
        let bytes = repr.as_mut();
        for (j, limb) in RC_LIMBS[i].iter().enumerate() { 
            bytes[8*j..8*j + 8].copy_from_slice(&limb.to_le_bytes()); // for each limb convert to little endian bytes and place in repr
        }
        F::from_repr(repr).expect("[!] Error converting to field element") // add field element into array returned
    })
}

// chip configuration for Poseidon2 sponge and permutation
#[derive(Clone, Debug)]
pub struct Poseidon2ChipConfig {
    advice: [Column<Advice>; 31],   // 31 advice columns for a wide construction
    instance: Column<Instance>,     // for exposing public values
    s_init: Selector,               // ensures correct starting values at start of permutation
    s_e1: Selector,                 // selector computes RF/2 external rounds in one row (row 0)
    s_i: [Selector; 4],             // each selector computes 14 RP internal rounds giving us 14*4 = 56 internal rounds in 4 rows 
    s_e2: Selector,                 // selector computes the last RF/2 external rounds in one row (row 5)
    s_digest: Selector              // 
}


// structure for the Poseidon2 chip that holds the configuration
#[derive(Clone, Debug)]
pub struct Poseidon2Chip<F: PrimeField> {
    config: Poseidon2ChipConfig,
    rcs: [F; 80],
    _marker: PhantomData<F>
}


// structure to hold the 6 rows for a permutation as a trace for synthesis
struct Trace<F: PrimeField> {
    rows: [[F; 31]; 6],
    last_b: [F; 3]
}


// implement the Chip trait for the PoseidonChip
impl<F: PrimeField> Chip<F> for Poseidon2Chip<F> {
    type Config = Poseidon2ChipConfig;
    type Loaded = ();

    // getter for the configuration
    fn config(&self) -> &Self::Config {
        &self.config
    }

    // getter for the loaded field
    fn loaded(&self) -> &Self::Loaded {
        &()
    }
}


// helper function to query an advice column at a rotation
fn adv<F: PrimeField>(meta: &mut VirtualCells<F>, col: Column<Advice>, rot: Rotation)
    -> Expression<F> { meta.query_advice(col, rot) }


// helper function for MixLayer (ML) using the circular matrix formed by (2, 1, 1) and the state vector x
fn mul_me<F: PrimeField>(x: &[Expression<F>; 3]) -> [Expression<F>; 3] {
    let s = x[0].clone() + x[1].clone() + x[2].clone();
    [x[0].clone() + s.clone(), x[1].clone() + s.clone(), x[2].clone() + s]
}


/* helper fuction of MixLayer (ML) using the circuit matrix for internal rounds, uses coefficient vectors
*  Arguments: x -> three coefficient vectors each holding NB=17 field elements
*  Returns: the three coefficient vectors representing the lane values after MDS multiplication
*  Notes: basis variables are cell values so with 17 basis variables that is A0, A1, A2, b0, b1, ..., b13
*  Notes: we use 17 basis variables since an internal row is 3 checkpoint values + 14 SB outputs 
*/
fn mul_mi_coeffs<F: PrimeField>(x: &[[F; NB]; 3]) -> [[F; NB]; 3] {
    let mut out = [[F::ZERO; NB]; 3];
    // for loop with i iterating over every coefficient position
    for i in 0..NB {
        let s = x[0][i] + x[1][i] + x[2][i]; // the sum of coefficients for the ith variable
        out[0][i] = x[0][i] + s;
        out[1][i] = x[1][i] + s;
        out[2][i] = x[2][i] + x[2][i] + s;
    }
    out
}


// construct the lanes as coefficient vectors and compute the 14 internal rounds 
fn internal_forms<F: PrimeField>() -> Vev<[[F; NB]; 3]> {
    let mut lanes = [[F; NB]; 3];
    for i in 0..3 {
        lanes[i][i] = F::ONE; // lane0 is A0 so we set the A0 coefficient to 1, lane1 is A1 so we set A1 coefficient to 1 etc,
    }

    let mut linear_forms = vec![lanes]; // the linear forms start with the 3 lanes
    for i in 0..14 { // for loop over 14 internal rounds
        let mut x = lanes; 
        x[0] = [F::ZERO; NB]; 
        x[0][3 + j] =  F::ONE; // in each round, set coefficient of b_{j} to 1 so lane0 becomes the output b_{j}
        lanes = mul_mi_coeffs(&x); // apply ML for round j
        linear_forms.push(lanes); // store the results of round j's ML transformation 
    }
}


/* compute the sum of all coefficients multiplied by their respective basis variable
*  Arguments: basis  -> 17 cells as Expressions at a given rotation (no values just cells during circuit construction)
*             coeffs -> the array of coefficients to multiply with each basis variable, giving the value of a lane at a rotation
*  Returns: the sum of all coefficients multiplied by the basis as an Expression
*/
fn linear_combine<F: PrimeField>(basis: &[Expression<F>; NB], coeffs: &[F; NB]) -> Expression<F> {
    let mut acc = Expression::Constant(F::ZERO); // initialize the expression returned as 0
    for i in 0..NB { // for loop iterating over all basis variables
        if coeffs[i] != 0 { // if a coefficient is 0 then we would just be adding 0, so skip
            acc = acc + Expression::Constant(coeffs[i]) * basis[i].clone();
        }
    }
    acc
}


/* Construct the basis using the right checkpoint cells and b cells from the set of 31 advice cols
*   Arguments: cols -> the 31 advice columns
               meta -> the planner over the virtual cells
               rot  -> the rotation to form the basis from
    Returns: the basis as an expression 
*/
fn construct_basis<F: PrimeField>(meta: &mut VirtualCells<F>, cols: &[Column<Advice>; 31], rot: Rotation) -> [Expression<F>; NB] {
    core::array::from_fn(|i| {
        if i < 3 { adv(meta, cols[i], rot) } // checkpoint cells
        else { adv(meta, cols[4 + 2*(i-3)], rot) } // get the b cell at round j = i-3
    })
}


// helper function to recompute lane values given starting lanes, and b cells (from S-Box outputs)
fn recompute_end_lanes<F: PrimeField>(meta: &mut VirtualCells<F>, advice: [Column<Advice>; 31], rot: Rotation) -> [Expression<F>; 3] {
    let basis = construct_basis(meta, &advice, rot);
    let end_form = internal_forms::<F>()[14]; // grab the final linear combinations after the 14th internal round is done
    [lin(&basis, &end[0]), lin(&basis, &end[1]), lin(&basis, &end[2])] // return expressions for each lane after the 14 rounds are done
}


/* Construct the constraints for an internal round
*  Arguments: meta -> planner over virtual cells
              cols -> 31 advice columns
              s    -> expression for the gate's selector
              rcs  -> the 14 round constants needed (one per internal round)
              constraints -> vector of constraints to add to
*  Returns:
*/
fn compute_internal_constraints<F: PrimeField>(
    meta: &mut VirtualCells<F>, 
    cols: [Column<Advice>; 31], 
    s: &Expression<F>, 
    rcs: &[F],
    constraints: &mut Vec<Expression<F>>) {
        let basis = construct_basis(meta, &cols, rot);
        let linear_forms = internal_forms::<F>();
        for i in 0..14 {
            let a = lin(&basis, linear_forms[i][0]) + Expression::Constant(rcs[i]); // round i lane0 + RC
            let q = adv(meta, advice[3 + 2 * j], Rotation::cur());
            let b = basis[3 + j].clone();
            constraints.push(s.clone() * (q.clone() - a.clone() * a.clone()));
            constraints.push(s.clone() * (b - q.clone() * q * a));
        }
    }

/*
* Gate Purpose: bake in the initial absorb for the t lanes to values [0, 0, 0] and constrain the values
* Columns used: adv0 -> lane0, adv1 -> lane1, adv2 -> lane2
* Constraints: [adv0_curr - 0, adv1_curr - 0, adv2_curr - 0]
*/
fn create_init_gate<F: PrimeField> (
    meta: &mut ConstraintSystem<F>,
    advice: [Column<Advice>; 3], // pass A19, A21, A23 here 
    s_init: Selector
) {
    meta.create_gate("ps_init", |meta| {
        let s_init = meta.query_selector(s_init);
        let b = [
            adv(meta, advice[0], Rotation::cur()),
            adv(meta, advice[1], Rotation::cur()),
            adv(meta, advice[2], Rotation::cur())
        ];

        vec![
            s_init.clone() * b[0].clone(), 
            s_init.clone() * b[1].clone(), 
            s_init.clone() * b[2].clone()
        ]
    });
}


/*
* Gate Purpose: compute RF/2 external rounds in the using the e1 selector
* Columns used: A0, ..., A23 for the 24 cells of SB q, b values, A24 and A25 for the elements to absorb
* Constraints: q = a^{2} constrained, b = q^{2}*a constrained, a is an ARC/ML function of previous cells
*/
fn create_e1_gate<F: PrimeField> (
    meta: &mut ConstraintSystem<F>,
    advice: [Column<Advice>; 31],
    s_e1: Selector,
    rc: [&[F]; 4] // pass the round constants needed (3 per round, 4 rounds total)
) {
    meta.create_gate("e1_gate", |meta| {
        let s_e1 = meta.query_selector(s_e1);
        let b_prev = [
            adv(meta, advice[19], Rotation::prev()), 
            adv(meta, advice[21], Rotation::prev()), 
            adv(meta, advice[23], Rotation::prev())
        ];
        let m0 = adv(meta, advice[24], Rotation::cur()); // this rows messsage elements to be absorbed 
        let m1 = adv(meta, advice[25], Rotation::cur());
        let mut state = mul_me(&b_prev); // this is the ML layer for the end of the last permutation
        state[0] = state[0].clone() + m0; // absorb the next block now that the last permutation is finished
        state[1] = state[1].clone() + m1; 
        let mut lanes = mul_me(&state); // initial ML transformation before any external round happens
        
        let mut constraints = vec![]; // vector to hold all constraints
        for i in 0..4 { // for loop with 4 iterations since we are doing RF / 2 = 4 rounds in this gate
            let mut sbox_out = vec![]; // vector to hold the S-Box outputs
            for j in 0..3 { // perform ARC and SB over all 3 lanes, storing S-Box output in sbox_out
                let a = lanes[j].clone() + Expression::Constant(rc[i][j]); 
                let a_sq = adv(meta, advice[6*i + 2*j], Rotation::cur()); // multiply by 6 to get to the correct start col, each RF round takes 6 cols
                let b = adv(meta, advice[6*i + 2*j + 1], Rotation::cur()); // a_sq = a*a, b = a_sq * a_sq * a = a^5
                sbox_out.push(b.clone());

                // 24 constraints over the 12 a_sq values and the 12 b values
                constraints.push(s_e1.clone() * (a_sq.clone() - a.clone() * a.clone()));
                constraints.push(s_e1.clone() * (b.clone() - a_sq.clone() * a_sq.clone() * a.clone()));
            }
            if i < 3 { lanes = mul_me(&[sbox_out[0].clone(), sbox_out[1].clone(), sbox_out[2].clone()]); }
        }

        constraints // return the constraints as required by create_gate
    });
}


/*
* Gate Purpose: compute RP/4 = 14 internal rounds in the next row using the i0 selector
* Columns used: A0, A1, A2 for the current state (ML from previous row), q and b in the subsequent pairs of cols
* Constraints: q = a^{2} constrained, b = q^{2}*a constrained, a is an ARC/ML function of previous cells
*/
fn create_i0_gate<F: PrimeField>(
    meta: &mut ConstraintSystem<F>,
    advice: [Column<Advice>; 31],
    s_i0: Selector,
    rc: &[F] // 14 RP rounds, each RP round only has lane0 go into ARC
) {
    meta.create_gate("i0_gate", |meta| {
        let s_i0 = meta.query_selector(s_i0);
        let b_prev = [
            adv(meta, advice[19], Rotation::prev()), 
            adv(meta, advice[21], Rotation::prev()), 
            adv(meta, advice[23], Rotation::prev())
        ];
        let start = mul_me(&b_prev); // complete last ML which was deferred from E1 to here
        let mut lanes_cur = [ // A0, A1, A2 hold MDS(A19_prev, A21_prev, A23_prev)
            adv(meta, advice[0], Rotation::cur()),
            adv(meta, advice[1], Rotation::cur()),
            adv(meta, advice[2], Rotation::cur())
        ];

        // constraints for the I0 gate
        let mut constraints = vec![];
        for i in 0..3 { // 3 constraints for A0, A1, A2 <-> A19, A21, A23 (previous row, MDS multiplied)
            constraints.push(s_i0.clone() * (lanes_cur[i].clone() - start[i].clone()));
        }

        // 14 internal RP rounds 
        for i in 0..14 {
            let a = lanes_cur[0].clone() + Expression::Constant(rc[i]); // ARC
            let a_sq = adv(meta, advice[3 + 2*i], Rotation::cur()); // a_sq stored in A3, b stored in A4 and so on
            let b = adv(meta, advice[3 + 2*i + 1], Rotation::cur());

            // 28 constraints, 2 per RP round performed
            constraints.push(s_i0.clone() * (a_sq.clone() - a.clone() * a.clone()));
            constraints.push(s_i0.clone() * (b.clone() - a_sq.clone() * a_sq.clone() * a.clone()));

            if i < 13 { lanes_cur = mul_mi(&[b, lanes_cur[1].clone(), lanes_cur[2].clone()]); } // deferred to I1 for last I0 RP round
        }
        constraints
    });
}


/*
* Gate Purpose: compute RP/4 = 14 internal rounds in the next row using the int selector
* This helper function creates all 3 internal gates but needs to be 3 distinct gates because the round constants are different
* Columns used: A0, A1, A2 for the state after ML from previous row, q and b in the subsequent pairs of cols
* Constraints: q = a^{2} constrained, b = q^{2}*a constrained, a is an ARC/ML function of previous cells
*/
fn create_int_gate<F: PrimeField> (
    meta: &mut ConstraintSystem<F>, 
    advice: [Column<Advice>; 31],
    s_int: Selector,
    rc: &[F]
) {
    meta.create_gate("int_gate", |meta| {
        let s_int = meta.query_selector(s_int);
        let start = recompute_end_lanes(meta, advice, Rotation::prev());
        let mut lanes_cur = [ // A0, A1, A2 hold MDS(A19_prev, A21_prev, A23_prev)
            adv(meta, advice[0], Rotation::cur()),
            adv(meta, advice[1], Rotation::cur()),
            adv(meta, advice[2], Rotation::cur())
        ];

        // constraints for the internal gate(s)
        let mut constraints = vec![];
        for i in 0..3 { // 3 constraints for A0, A1, A2 <-> reconstruct_end_lanes()
            constraints.push(s_int.clone() * (lanes_cur[i].clone() - start[i].clone()));
        }

        // 14 internal RP rounds 
        for i in 0..14 {
            let a = lanes_cur[0].clone() + Expression::Constant(rc[i]); // ARC
            let a_sq = adv(meta, advice[3 + 2*i], Rotation::cur()); // a_sq stored in A3, b stored in A4 and so on
            let b = adv(meta, advice[3 + 2*i + 1], Rotation::cur());

            // 28 constraints, 2 per RP round performed
            constraints.push(s_int.clone() * (a_sq.clone() - a.clone() * a.clone()));
            constraints.push(s_int.clone() * (b.clone() - a_sq.clone() * a_sq.clone() * a.clone()));

            if i < 13 { lanes_cur = mul_mi(&[b, lanes_cur[1].clone(), lanes_cur[2].clone()]); } // deferred to next gate for last RP round
        }
        constraints
    });
}


/*
* Gate Purpose: compute RF/2 external rounds in the using the e2 selector
* Columns used: A0, ..., A31: (A0, A1, A2) are the MDS outputs but the lanes need to be recomputed
* Constraints: q = a^{2} constrained, b = q^{2}*a constrained, a is an ARC/ML function of previous cells
*/
fn create_e2_gate<F: PrimeField> (
    meta: &mut ConstraintSystem<F>, 
    advice: [Column<Advice>; 31],
    s_e2: Selector,
    rc: [&[F]; 4] // pass the round constants needed (3 per round, 4 rounds total)
) {
    meta.create_gate("e2_gate", |meta| {
        let s_e2 = meta.query_selector(s_e2);
        let mut lanes = recompute_end_lanes(meta, advice, Rotation::prev()); // I3 end lane values (after ML)
        let mut constraints = vec![];

        // perform and constrain q, b over 4 RF rounds
        for i in 0..4 {
            let mut sbox_out = vec![];
            for j in 0..3 {
                let a = lanes[j].clone() + Expression::Constant(rc[i][j]); 
                let a_sq = adv(meta, advice[6*i + 2*j], Rotation::cur()); // multiply by 6 to get to the correct start col, each RF round takes 6 cols
                let b = adv(meta, advice[6*i + 2*j + 1], Rotation::cur()); // a_sq = a*a, b = a_sq * a_sq * a = a^5
                sbox_out.push(b.clone());

                // 24 constraints over the 12 a_sq values and the 12 b values
                constraints.push(s_e2.clone() * (a_sq.clone() - a.clone() * a.clone()));
                constraints.push(s_e2.clone() * (b.clone() - a_sq.clone() * a_sq.clone() * a.clone()));
            }
            if i < 3 { lanes = mul_me(&[sbox_out[0].clone(), sbox_out[1].clone(), sbox_out[2].clone()]); }
        }
        constraints
    });
}


/*
* Gate Purpose: maps the digest from the end of the permutation to the instance column
* Columns used: instance, SB outputs from E2 (A19, A21, A23)
* Constraints: ensure equality between the hash in the instance column and the squeezed element
*/
fn create_digest_gate<F: PrimeField>(
    meta: &mut ConstraintSystem<F>, 
    advice: [Column<Advice>; 4], // pass A19, A21, A23, A24 here
    instance: Column<Instance>, 
    s_digest: Selector
) {
    meta.create_gate("digest_gate", |meta| {
        let s_digest = meta.query_selector(s_digest);
        let b_prev = [
            adv(meta, advice[0], Rotation::cur()), 
            adv(meta, advice[1], Rotation::cur()), 
            adv(meta, advice[2], Rotation::cur())
        ];
        let lanes = mul_me(&b_prev); // E2 end lane values (after ML)
        let hash = adv(meta, advice[3], Rotation::cur()); // gets the hash value written into the instance column

        // only constraint is ensuring equality between the rate element squeezed and the hash
        vec![
            s_digest * (lanes[0].clone() - hash)
        ]
    });
}


// implementation of additional methods for the Poseidon2 chip
impl<F: PrimeField> Poseidon2Chip<F> {
    // constructor
    pub fn construct(config: <Self as Chip<F>>::Config) -> Self {
        Poseidon2Chip { config, rcs: get_rcs::<F>(), _marker: PhantomData }
    }

    // configure the chip with all the gates and constraints
    pub fn configure(
        meta: &mut ConstraintSystem<F>, 
        advice: [Column<Advice>; 31],
        instance: Column<Instance>,
        rc: &[F; 80] // 24 RCs for RF rounds, 56 RCs for RP rounds, 80 total
    ) -> <Self as Chip<F>>::Config {
        // enable equality on instance column and A24 to copy constrain digest values
        meta.enable_equality(advice[24]);
        meta.enable_equality(advice[25]);
        meta.enable_equality(instance);

        // make the needed selectors
        let s_init = meta.selector();
        let s_digest = meta.selector();
        let s_e1 = meta.selector();
        let s_e2 = meta.selector();
        let s_i0 = meta.selector();
        let s_i1 = meta.selector();
        let s_i2 = meta.selector();
        let s_i3 = meta.selector();

        create_init_gate(meta, [advice[19], advice[21], advice[23]], s_init);
        create_e1_gate(meta, advice, s_e1, [&rc[0..3], &rc[3..6], &rc[6..9], &rc[9..12]]);
        create_i0_gate(meta, advice, s_i0, &rc[24..38]);
        create_int_gate(meta, advice, s_i1, &rc[38..52]);
        create_int_gate(meta, advice, s_i2, &rc[52..66]);
        create_int_gate(meta, advice, s_i3, &rc[66..80]);
        create_e2_gate(meta, advice, s_e2, [&rc[12..15], &rc[15..18], &rc[18..21], &rc[21..24]]);
        create_digest_gate(meta, [advice[19], advice[21], advice[23], advice[24]], instance, s_digest);

        Poseidon2ChipConfig {
            advice,
            instance, 
            s_init,
            s_e1,
            s_i: [s_i0, s_i1, s_i2, s_i3],
            s_e2,
            s_digest
        }
    }
}


// helper function for synthesis performing MDS multiplication for external rounds
fn mul_e_syn<F: PrimeField> (x: &[F; 3]) -> [F; 3] {
    let s = x[0].clone() + x[1].clone() + x[2].clone();
    [x[0].clone() + s.clone(), x[1].clone() + s.clone(), x[2].clone() + s]
}


// helper function for synthesis performing MDS multiplication for internal rounds
fn mul_i_syn<F: PrimeField> (x: &[F; 3]) -> [F; 3] {
    let s = x[0].clone() + x[1].clone() + x[2].clone();
    [x[0].clone() + s.clone(), x[1].clone() + s.clone(), x[2].clone() + x[2].clone() + s.clone()]
}


// helper function for pow5 in synthesis
fn pow5_syn<F: PrimeField> (x: F) -> (F, F) {
    let q = x.clone() * x.clone();
    let b = q.clone() * q.clone() * x.clone();
    (q, b)
}


// helper function for ARC RF round in synthesis
fn arc_syn_rf<F: PrimeField> (x: &[F; 3], rc: &[F; 3]) -> [F; 3] {
    [x[0].clone() + rc[0].clone(), x[1].clone() + rc[1].clone(), x[2].clone() + rc[2].clone()]
}


// helper function for computing cell values for an E1 or E2 row (returns cells and updated lanes)
fn external_row<F: PrimeField> (mut lanes: [F; 3], rcs: &[F]) -> ([F; 24], [F; 3]) {
    let mut cells = [F::ZERO; 24];
    let mut rc_ctr: usize = 0;
    for r in 0..4 {
        lanes = arc_syn_rf(&lanes, &[rcs[rc_ctr], rcs[rc_ctr+1], rcs[rc_ctr+2]]);
        let after_sb: [(F, F); 3] = [pow5_syn(lanes[0]), pow5_syn(lanes[1]), pow5_syn(lanes[2])]; // (q, b) tuples
        let q_vals: [F; 3] = [after_sb[0].0, after_sb[1].0, after_sb[2].0];
        let b_vals: [F; 3] = [after_sb[0].1, after_sb[1].1, after_sb[2].1];
        lanes = mul_e_syn(&b_vals);
        rc_ctr += 3;

        // write updated values to cells
        for i in 0..3 {
            cells[6*r+i*2] = q_vals[i];
            cells[6*r+i*2+1] = b_vals[i];
        }
    }

    (cells, lanes)
}


// helper function for computing cell values for an internal row (returns cells and updated lanes)
fn internal_row<F: PrimeField> (mut lanes: [F; 3], rcs: &[F]) -> ([F; 31], [F; 3]) {
    let mut cells = [F::ZERO; 31];
    let mut rc_ctr: usize = 0;

    // write the checkpoint values into A0, A1, A3
    cells[..3].copy_from_slice(&lanes);
    for r in 0..14 {
        let after_sb = pow5_syn(lanes[0] + rcs[rc_ctr]);
        let q_val = after_sb.0;
        let b_val = after_sb.1;
        lanes = mul_i_syn(&[b_val, lanes[1], lanes[2]]);
        rc_ctr += 1;
        cells[3+r*2] = q_val;
        cells[4+r*2] = b_val;
    }

    (cells, lanes)
}


// permutation trace helper using the external row / internal row helpers
// trace of one block through one permutation
fn permutation_trace<F: PrimeField> (b_prev: [F; 3], rcs: [F; 80], m: [F; 2]) -> Trace<F> {
    let mut rows: [[F; 31]; 6] = [[F::ZERO; 31]; 6];
    let mut state = mul_e_syn(&b_prev); // finish previous block's MDS mul
    state[0] += m[0];
    state[1] += m[1];
    let (e1, mut lanes) = external_row(mul_e_syn(&state), &rcs[0..12]); // do initial MDS mul here
    rows[0][..24].copy_from_slice(&e1); // copy (q, b) tuples into trace row

    for i in 0..4 { // RP rounds use round constants [24, 80)
        let (int_cells, next) = internal_row(lanes, &rcs[24+14*i..24+14*(i+1)]);
        rows[i+1] = int_cells;
        lanes = next;
    }

    let (e2, _out) = external_row(lanes, &rcs[12..24]);
    rows[5][..24].copy_from_slice(&e2);

    Trace {
        rows, 
        last_b: [e2[19], e2[21], e2[23]] // last b values from E2 for next permutation
    }
}


// implement private functions for the chip
impl<F: PrimeField> Poseidon2Chip<F> {
    // take a permutation trace for a block and write it into the region, activating selectors
    fn assign_block(
        &self,
        region: &mut Region<'_, F>,
        row_offset: usize,
        trace: &Value<Trace<F>>
    ) -> Result<(), Error> {
        let chip_config = &self.config();
        let row_selectors = [chip_config.s_e1, chip_config.s_i[0], chip_config.s_i[1], chip_config.s_i[2], chip_config.s_i[3], chip_config.s_e2];
        for i in 0..6 { // for loop of 6 iterations for the 6 rows needed to hold the permutation
            let n_cols = if i == 0 || i == 5 { 24 } else { 31 }; // number of columns for RF and RP rounds differs
            for j in 0..n_cols {
                region.assign_advice(
                    || "cell", 
                    chip_config.advice[j], 
                    row_offset + i, 
                    || trace.as_ref().map(|t| t.rows[i][j]))?; // write value into circuit at needed position
            }
            row_selectors[i].enable(region, row_offset + i)?;
        }
        Ok(())
    }
}


// trait for the sub-functions of the poseidon permutation
pub trait Poseidon2Instructions<F: PrimeField>: Chip<F> {
    type Num;

    // hash
    fn hash(
        &self, 
        layouter: &mut impl Layouter<F>,
        blocks: &[[AssignedCell<F, F>; 2]] // array of all blocks of size r = 2
    ) -> Result<AssignedCell<F, F>, Error>; // returns the state after the permutation runs
}


// implement the needed functionality for synthesis with the chip
impl<F: PrimeField> Poseidon2Instructions<F> for Poseidon2Chip<F> {
    type Num = Number<F>;

    // hash function
    fn hash(
        &self, 
        layouter: &mut impl Layouter<F>,
        blocks: &[[AssignedCell<F, F>; 2]]
    ) -> Result<AssignedCell<F, F>, Error> {
        let chip_config = self.config();

        layouter.assign_region(
            || "hash_region", |mut region| {
                let mut row_offset = 0;
                // init gate activation - assign [0, 0, 0] as the state prologue
                region.assign_advice(|| "s0", chip_config.advice[19], row_offset, F::ZERO)?;
                region.assign_advice(|| "s1", chip_config.advice[21], row_offset, F::ZERO)?; 
                region.assign_advice(|| "s2", chip_config.advice[23], row_offset, F::ZERO)?; 
                chip_config.s_init.enable(&mut region, row_offset)?;
                row_offset += 1;

                // track the last b values from the previous permutation ([0, 0, 0] for first block)
                let mut b_prev: Value<[F; 3]> = Value::known([F::ZERO; 3]);
                for block in blocks {
                    // using copy_advice copies block[0/1] cell value into A24/25 and constrains equal
                    block[0].copy_advice(|| "m0", &mut region, chip_config.advice[24], row_offset)?; // absorb m0
                    block[1].copy_advice(|| "m1", &mut region, chip_config.advice[25], row_offset)?; // absorb m1

                    // compute the permutation for the block in one call to permutation_trace
                    let trace = b_prev
                        .zip(block[0].value().copied())
                        .zip(block[1].value().copied())
                        .map(|((bp, m0), m1)| permutation_trace(bp, self.rcs, [m0, m1]));

                    self.assign_block(&mut region, row_offset, &trace)?;
                    b_prev = trace.as_ref().map(|t| t.last_b);
                    row_offset += 6;
                }

                let last = row_offset - 1; // row where the digest lives once all blocks are permuted
                let digest_val = b_prev.map(|b| mul_e_syn(&b)[0]); // do last MDS mul and grab 1st element
                let digest_cell = region.assign_advice(|| "digest", chip_config.advice[24], last, || digest_val)?;
                chip_config.s_digest.enable(&mut region, last)?;

                Ok(digest_cell)
            }
        )
    }
} 


// test cases to ensure Poseidon2 is correctly implemented 
#[cfg(test)]
mod tests {
    use super::*;
    use ff::PrimeField;
    use halo2_proofs::{circuit::SimpleFloorPlanner, dev::MockProver, pasta::Fp, plonk::Circuit};

    // structure for the Poseidon2 circuit
    #[derive(Default)]
    struct Poseidon2Circuit {
        blocks: Vec<[Value<Fp>; 2]> // all the blocks to be absorbed and permuted
    }

    impl Circuit<Fp> for Poseidon2Circuit {
        type Config = Poseidon2ChipConfig;
        type FloorPlanner = SimpleFloorPlanner;

        fn without_witnesses(&self) -> Self {
            Self::defualt()
        }

        // configure the circuit with the Poseidon2Chip
        fn configure(meta: &mut ConstraintSystem<Fp>) -> Self::Config {
            let advice: [Column<Advice>; 31] = core::array::from_fn(|_| meta.advice_column());
            let instance = meta.instance_column();
            let rcs = get_rcs::<Fp>();
            let chip_config = Poseidon2Chip::<Fp>::configure(meta, advice, instance, &rcs);

            chip_config
        }

        // syntesize the circuit
        fn synthesize(&self, config: Self::Config, mut layouter: impl Layouter<Fp>) -> Result<(), Error> {
            let chip = Poseidon2Chip::<Fp>::construct(config);
            let block: [Fp; 2] = []
        }
    }
}