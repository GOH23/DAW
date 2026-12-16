use super::*;

fn load(frames: usize) -> Command {
    Command::Load(Clip {
        frames: vec![[0.75, -0.25]; frames].into(),
        rate: 48000,
    })
}

#[test]
fn silent_until_trigger_then_exact_length_and_silence() {
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(load(257)).unwrap();
    let mut buffer = [1.0f32; 256];
    rt.render(&mut buffer, 2);
    assert_eq!(buffer, [0.0; 256]);
    ui.send(Command::Trigger).unwrap();
    rt.render(&mut buffer, 2);
    assert_eq!(&buffer[128..130], &[0.75, -0.25]);
    assert_eq!(rt.status.position.load(Relaxed), 128);
    rt.render(&mut buffer, 2);
    assert_eq!(rt.cursor, Some(256));
    rt.render(&mut buffer, 2);
    assert_eq!(rt.cursor, None);
    assert_eq!(buffer, [0.0; 256]);
}

#[test]
fn stop_and_retrigger_fade_across_small_blocks() {
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(load(500)).unwrap();
    ui.send(Command::Trigger).unwrap();
    rt.render(&mut [0.0f32; 128], 1);
    ui.send(Command::Trigger).unwrap();
    let mut mono = [0.0f32; 100];
    rt.render(&mut mono, 1);
    assert_eq!(mono, [0.25; 100]);
    assert_eq!(rt.cursor, Some(100));
    ui.send(Command::Stop).unwrap();
    for block in mono.chunks_mut(13) {
        rt.render(block, 1);
    }
    assert_eq!(mono[0], 0.25);
    assert!(mono.windows(2).all(|p| p[0] >= p[1]));
    assert_eq!(mono[FADE], 0.0);
    assert_eq!(rt.cursor, None);
}

#[test]
fn integer_device_and_surround_silence() {
    let (mut ui, mut rt) = pair(Arc::default());
    ui.send(load(256)).unwrap();
    ui.send(Command::Trigger).unwrap();
    let mut data = [1u16; 4 * 128];
    rt.render(&mut data, 4);
    assert_eq!(&data[4 * 64..4 * 65], &[57344, 24576, 32768, 32768]);
}

#[test]
fn command_queue_is_bounded_even_if_gui_floods_it() {
    let (mut ui, mut rt) = pair(Arc::default());
    for _ in 0..COMMANDS {
        ui.send(Command::Stop).unwrap();
    }
    assert!(ui.send(Command::Trigger).is_err());
    rt.render(&mut [0i16; 8], 2);
    assert_eq!(rt.commands.slots(), COMMANDS - MAX_PER_BLOCK);
}

#[test]
fn no_heap_activity_in_render_even_if_return_queue_fills() {
    let (mut ui, mut rt) = pair(Arc::default());
    let mut block = [0.0f32; 256];
    let mut render = |rt: &mut Renderer| {
        let counts = allocation_counter::measure(|| rt.render(&mut block, 2));
        assert_eq!(counts.count_total, 0, "allocation");
        assert_eq!(counts.count_current, 0, "deallocation");
    };
    ui.send(load(512)).unwrap();
    ui.send(Command::Trigger).unwrap();
    render(&mut rt);
    ui.send(Command::Trigger).unwrap();
    render(&mut rt);
    for frames in 300..305 {
        ui.send(load(frames)).unwrap();
    }
    ui.send(Command::Trigger).unwrap();
    render(&mut rt);
    assert!(rt.pending_return.is_some());
    render(&mut rt);
    for _ in 0..3 {
        ui.collect_retired();
        render(&mut rt);
    }
    assert_eq!(rt.clip.as_ref().unwrap().frames.len(), 304);
    assert!(rt.pending_return.is_none());
    assert_eq!(rt.cursor, Some(256));
    render(&mut rt);
    assert_eq!(rt.cursor, None);
    ui.send(Command::Stop).unwrap();
    render(&mut rt);
}
