use mpeg2ts_reader::{
    StreamType,
    demultiplex::{self, DemuxContext, FilterChangeset, FilterRequest, PacketFilter},
    packet::{Packet, Pid},
    pes::{ElementaryStreamConsumer, PesContents, PesHeader, PesPacketFilter},
    psi,
};

pub(super) enum Filter {
    Pat(demultiplex::PatPacketFilter<Context>),
    Pmt(demultiplex::PmtPacketFilter<Context>),
    Audio(PesPacketFilter<Context, Audio>),
    Ignore(demultiplex::NullPacketFilter<Context>),
}

impl PacketFilter for Filter {
    type Ctx = Context;

    fn consume(&mut self, context: &mut Context, packet: &Packet<'_>) {
        match self {
            Self::Pat(filter) => filter.consume(context, packet),
            Self::Pmt(filter) => filter.consume(context, packet),
            Self::Audio(filter) => {
                if packet
                    .adaptation_field()
                    .is_some_and(|field| field.discontinuity_indicator())
                {
                    *filter = PesPacketFilter::new(Audio);
                }
                filter.consume(context, packet);
            }
            Self::Ignore(filter) => filter.consume(context, packet),
        }
    }
}

pub(super) struct Context {
    changes: FilterChangeset<Filter>,
    audio_pid: Option<Pid>,
    pub(super) payload: [u8; Packet::SIZE + 6],
    pub(super) payload_len: usize,
    pub(super) error: Option<&'static str>,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            changes: FilterChangeset::default(),
            audio_pid: None,
            payload: [0; Packet::SIZE + 6],
            payload_len: 0,
            error: None,
        }
    }
}

impl Context {
    pub(super) fn reset_program(&mut self) {
        self.changes = FilterChangeset::default();
        self.audio_pid = None;
    }

    fn append(&mut self, bytes: &[u8]) {
        let end = self.payload_len + bytes.len();
        if let Some(target) = self.payload.get_mut(self.payload_len..end) {
            target.copy_from_slice(bytes);
            self.payload_len = end;
        } else {
            self.error = Some("MPEG-TS audio payload exceeds one packet and an ADTS prefix");
        }
    }
}

impl DemuxContext for Context {
    type F = Filter;

    fn filter_changeset(&mut self) -> &mut FilterChangeset<Filter> {
        &mut self.changes
    }

    fn construct(&mut self, request: FilterRequest<'_, '_>) -> Filter {
        match request {
            FilterRequest::ByPid(psi::pat::PAT_PID) => {
                Filter::Pat(demultiplex::PatPacketFilter::default())
            }
            FilterRequest::Pmt {
                pid,
                program_number,
            } => Filter::Pmt(demultiplex::PmtPacketFilter::new(pid, program_number)),
            FilterRequest::ByStream {
                stream_type: StreamType::ADTS,
                stream_info,
                ..
            } if self
                .audio_pid
                .is_none_or(|pid| pid == stream_info.elementary_pid()) =>
            {
                self.audio_pid = Some(stream_info.elementary_pid());
                Filter::Audio(PesPacketFilter::new(Audio))
            }
            _ => Filter::Ignore(demultiplex::NullPacketFilter::default()),
        }
    }
}

pub(super) struct Audio;

impl ElementaryStreamConsumer<Context> for Audio {
    fn start_stream(&mut self, _context: &mut Context) {}

    fn begin_packet(&mut self, context: &mut Context, header: PesHeader<'_>) {
        match header.contents() {
            PesContents::Parsed(Some(contents)) => {
                context.append(contents.payload());
            }
            PesContents::Payload(payload) => context.append(payload),
            PesContents::Parsed(None) => context.error = Some("invalid MPEG-TS audio PES header"),
        }
    }

    fn continue_packet(&mut self, context: &mut Context, payload: &[u8]) {
        context.append(payload);
    }

    fn end_packet(&mut self, _context: &mut Context) {}

    fn continuity_error(&mut self, context: &mut Context) {
        context.error = Some("MPEG-TS audio continuity counter changed unexpectedly");
    }
}
