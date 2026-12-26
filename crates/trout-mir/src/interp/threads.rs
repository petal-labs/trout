use super::*;
impl Machine<'_> {
    pub(super) fn thread_pair(
        &mut self,
        names: &[String; 2],
        ids: [usize; 2],
        words: [usize; 2],
    ) -> Result<i64, InterpError> {
        let frame = |i: usize| {
            (0..words[i])
                .map(|n| {
                    let (root, k) = self.word_address(ids[i], n as i64)?;
                    self.read_word(root, k)
                })
                .collect::<Result<Vec<_>, InterpError>>()
        };
        let (a, b) = (frame(0)?, frame(1)?);
        let functions = &self.fns;
        let overhead = self.pool_slice_overhead;
        let budget = self.max_steps.saturating_sub(self.steps);
        let run = |name: &str, frame: Vec<MVal>| -> Result<_, InterpError> {
            let mut child = Machine::new(
                trout_runtime::standard_io::FileTable::simulated(),
                functions.clone(),
                overhead,
                budget,
            );
            child.mem.push(frame);
            child.exec_fn(name, &[MVal::Ptr(0)])?;
            Ok((std::mem::take(&mut child.mem[0]), child.steps))
        };
        let mut result_a = None;
        let mut result_b = None;
        let status = trout_runtime::threads::simulate(
            &mut self.files,
            || result_a = Some(run(&names[0], a)),
            || result_b = Some(run(&names[1], b)),
        );
        if status == 0 {
            for (id, result) in ids.into_iter().zip([result_a, result_b]) {
                let (frame, steps) = result.ok_or_else(|| ierr("worker did not join"))??;
                self.steps = self.steps.saturating_add(steps);
                if self.steps > self.max_steps {
                    return Err(ierr("MIR thread scope exceeded step limit"));
                }
                for (i, value) in frame.into_iter().enumerate() {
                    let (root, k) = self.word_address(id, i as i64)?;
                    self.write_word(root, k, value)?;
                }
            }
        }
        Ok(status)
    }
}
