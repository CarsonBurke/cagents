// Written by ../protocol.py; change that instead.

/// A kind of Wayland object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Interface {
    WlDisplay,
    WlRegistry,
    WlCallback,
    WlCompositor,
    WlShmPool,
    WlShm,
    WlBuffer,
    WlDataOffer,
    WlDataSource,
    WlDataDevice,
    WlDataDeviceManager,
    WlShell,
    WlShellSurface,
    WlSurface,
    WlSeat,
    WlPointer,
    WlKeyboard,
    WlTouch,
    WlOutput,
    WlRegion,
    WlSubcompositor,
    WlSubsurface,
    XdgWmBase,
    XdgPositioner,
    XdgSurface,
    XdgToplevel,
    XdgPopup,
    WpViewporter,
    WpViewport,
    WpPresentation,
    WpPresentationFeedback,
    ZwpLinuxDmabufV1,
    ZwpLinuxBufferParamsV1,
    ZwpLinuxDmabufFeedbackV1,
    ZwpTabletManagerV2,
    ZwpTabletSeatV2,
    ZwpTabletToolV2,
    ZwpTabletV2,
    ZwpTabletPadRingV2,
    ZwpTabletPadStripV2,
    ZwpTabletPadGroupV2,
    ZwpTabletPadV2,
    ZwpTabletPadDialV2,
    WpAlphaModifierV1,
    WpAlphaModifierSurfaceV1,
    WpColorManagerV1,
    WpColorManagementOutputV1,
    WpColorManagementSurfaceV1,
    WpColorManagementSurfaceFeedbackV1,
    WpImageDescriptionCreatorIccV1,
    WpImageDescriptionCreatorParamsV1,
    WpImageDescriptionV1,
    WpImageDescriptionInfoV1,
    WpImageDescriptionReferenceV1,
    WpColorRepresentationManagerV1,
    WpColorRepresentationSurfaceV1,
    WpCommitTimingManagerV1,
    WpCommitTimerV1,
    WpContentTypeManagerV1,
    WpContentTypeV1,
    WpCursorShapeManagerV1,
    WpCursorShapeDeviceV1,
    ExtBackgroundEffectManagerV1,
    ExtBackgroundEffectSurfaceV1,
    ExtIdleNotifierV1,
    ExtIdleNotificationV1,
    WpFifoManagerV1,
    WpFifoV1,
    WpFractionalScaleManagerV1,
    WpFractionalScaleV1,
    WpLinuxDrmSyncobjManagerV1,
    WpLinuxDrmSyncobjTimelineV1,
    WpLinuxDrmSyncobjSurfaceV1,
    WpPointerWarpV1,
    WpSinglePixelBufferManagerV1,
    WpTearingControlManagerV1,
    WpTearingControlV1,
    XdgActivationV1,
    XdgActivationTokenV1,
    XdgWmDialogV1,
    XdgDialogV1,
    XdgSystemBellV1,
    XdgToplevelDragManagerV1,
    XdgToplevelDragV1,
    XdgToplevelIconManagerV1,
    XdgToplevelIconV1,
    XdgToplevelTagManagerV1,
    ZwpIdleInhibitManagerV1,
    ZwpIdleInhibitorV1,
    ZwpKeyboardShortcutsInhibitManagerV1,
    ZwpKeyboardShortcutsInhibitorV1,
    ZwpPointerConstraintsV1,
    ZwpLockedPointerV1,
    ZwpConfinedPointerV1,
    ZwpPointerGesturesV1,
    ZwpPointerGestureSwipeV1,
    ZwpPointerGesturePinchV1,
    ZwpPointerGestureHoldV1,
    ZwpPrimarySelectionDeviceManagerV1,
    ZwpPrimarySelectionDeviceV1,
    ZwpPrimarySelectionOfferV1,
    ZwpPrimarySelectionSourceV1,
    ZwpRelativePointerManagerV1,
    ZwpRelativePointerV1,
    ZwpTextInputV3,
    ZwpTextInputManagerV3,
    ZxdgDecorationManagerV1,
    ZxdgToplevelDecorationV1,
    ZxdgExporterV2,
    ZxdgImporterV2,
    ZxdgExportedV2,
    ZxdgImportedV2,
    ZxdgOutputManagerV1,
    ZxdgOutputV1,
    CosmicCornerRadiusManagerV1,
    CosmicCornerRadiusToplevelV1,
    CosmicCornerRadiusLayerV1,
    OrgKdeKwinBlurManager,
    OrgKdeKwinBlur,
}

/// One argument of a message, as it lies in the message's words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    Int,
    Uint,
    Fixed,
    Text,
    Array,
    Fd,
    Object(Option<Interface>),
    New(Option<Interface>),
}

#[derive(Debug)]
pub struct Shape {
    pub name: &'static str,
    /// The version of the object from which on this message exists.
    pub since: u32,
    /// Whether the object is gone with it.
    pub ends: bool,
    pub args: &'static [Arg],
}

#[derive(Debug)]
pub struct Description {
    pub name: &'static str,
    pub version: u32,
    pub requests: &'static [Shape],
    pub events: &'static [Shape],
}

impl Interface {
    pub fn describe(self) -> &'static Description {
        &TABLE[self as usize]
    }
    pub fn named(name: &str) -> Option<Self> {
        ALL.iter()
            .copied()
            .find(|face| face.describe().name == name)
    }
}

use {Arg as A, Interface as I, Shape as M};

static ALL: [I; 119] = [
    I::WlDisplay,
    I::WlRegistry,
    I::WlCallback,
    I::WlCompositor,
    I::WlShmPool,
    I::WlShm,
    I::WlBuffer,
    I::WlDataOffer,
    I::WlDataSource,
    I::WlDataDevice,
    I::WlDataDeviceManager,
    I::WlShell,
    I::WlShellSurface,
    I::WlSurface,
    I::WlSeat,
    I::WlPointer,
    I::WlKeyboard,
    I::WlTouch,
    I::WlOutput,
    I::WlRegion,
    I::WlSubcompositor,
    I::WlSubsurface,
    I::XdgWmBase,
    I::XdgPositioner,
    I::XdgSurface,
    I::XdgToplevel,
    I::XdgPopup,
    I::WpViewporter,
    I::WpViewport,
    I::WpPresentation,
    I::WpPresentationFeedback,
    I::ZwpLinuxDmabufV1,
    I::ZwpLinuxBufferParamsV1,
    I::ZwpLinuxDmabufFeedbackV1,
    I::ZwpTabletManagerV2,
    I::ZwpTabletSeatV2,
    I::ZwpTabletToolV2,
    I::ZwpTabletV2,
    I::ZwpTabletPadRingV2,
    I::ZwpTabletPadStripV2,
    I::ZwpTabletPadGroupV2,
    I::ZwpTabletPadV2,
    I::ZwpTabletPadDialV2,
    I::WpAlphaModifierV1,
    I::WpAlphaModifierSurfaceV1,
    I::WpColorManagerV1,
    I::WpColorManagementOutputV1,
    I::WpColorManagementSurfaceV1,
    I::WpColorManagementSurfaceFeedbackV1,
    I::WpImageDescriptionCreatorIccV1,
    I::WpImageDescriptionCreatorParamsV1,
    I::WpImageDescriptionV1,
    I::WpImageDescriptionInfoV1,
    I::WpImageDescriptionReferenceV1,
    I::WpColorRepresentationManagerV1,
    I::WpColorRepresentationSurfaceV1,
    I::WpCommitTimingManagerV1,
    I::WpCommitTimerV1,
    I::WpContentTypeManagerV1,
    I::WpContentTypeV1,
    I::WpCursorShapeManagerV1,
    I::WpCursorShapeDeviceV1,
    I::ExtBackgroundEffectManagerV1,
    I::ExtBackgroundEffectSurfaceV1,
    I::ExtIdleNotifierV1,
    I::ExtIdleNotificationV1,
    I::WpFifoManagerV1,
    I::WpFifoV1,
    I::WpFractionalScaleManagerV1,
    I::WpFractionalScaleV1,
    I::WpLinuxDrmSyncobjManagerV1,
    I::WpLinuxDrmSyncobjTimelineV1,
    I::WpLinuxDrmSyncobjSurfaceV1,
    I::WpPointerWarpV1,
    I::WpSinglePixelBufferManagerV1,
    I::WpTearingControlManagerV1,
    I::WpTearingControlV1,
    I::XdgActivationV1,
    I::XdgActivationTokenV1,
    I::XdgWmDialogV1,
    I::XdgDialogV1,
    I::XdgSystemBellV1,
    I::XdgToplevelDragManagerV1,
    I::XdgToplevelDragV1,
    I::XdgToplevelIconManagerV1,
    I::XdgToplevelIconV1,
    I::XdgToplevelTagManagerV1,
    I::ZwpIdleInhibitManagerV1,
    I::ZwpIdleInhibitorV1,
    I::ZwpKeyboardShortcutsInhibitManagerV1,
    I::ZwpKeyboardShortcutsInhibitorV1,
    I::ZwpPointerConstraintsV1,
    I::ZwpLockedPointerV1,
    I::ZwpConfinedPointerV1,
    I::ZwpPointerGesturesV1,
    I::ZwpPointerGestureSwipeV1,
    I::ZwpPointerGesturePinchV1,
    I::ZwpPointerGestureHoldV1,
    I::ZwpPrimarySelectionDeviceManagerV1,
    I::ZwpPrimarySelectionDeviceV1,
    I::ZwpPrimarySelectionOfferV1,
    I::ZwpPrimarySelectionSourceV1,
    I::ZwpRelativePointerManagerV1,
    I::ZwpRelativePointerV1,
    I::ZwpTextInputV3,
    I::ZwpTextInputManagerV3,
    I::ZxdgDecorationManagerV1,
    I::ZxdgToplevelDecorationV1,
    I::ZxdgExporterV2,
    I::ZxdgImporterV2,
    I::ZxdgExportedV2,
    I::ZxdgImportedV2,
    I::ZxdgOutputManagerV1,
    I::ZxdgOutputV1,
    I::CosmicCornerRadiusManagerV1,
    I::CosmicCornerRadiusToplevelV1,
    I::CosmicCornerRadiusLayerV1,
    I::OrgKdeKwinBlurManager,
    I::OrgKdeKwinBlur,
];

static TABLE: [Description; 119] = [
    Description {
        name: "wl_display",
        version: 1,
        requests: &[
            M {
                name: "sync",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlCallback))],
            },
            M {
                name: "get_registry",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlRegistry))],
            },
        ],
        events: &[
            M {
                name: "error",
                since: 1,
                ends: false,
                args: &[A::Object(None), A::Uint, A::Text],
            },
            M {
                name: "delete_id",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "wl_registry",
        version: 1,
        requests: &[M {
            name: "bind",
            since: 1,
            ends: false,
            args: &[A::Uint, A::New(None)],
        }],
        events: &[
            M {
                name: "global",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Text, A::Uint],
            },
            M {
                name: "global_remove",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "wl_callback",
        version: 1,
        requests: &[],
        events: &[M {
            name: "done",
            since: 1,
            ends: true,
            args: &[A::Uint],
        }],
    },
    Description {
        name: "wl_compositor",
        version: 7,
        requests: &[
            M {
                name: "create_surface",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlSurface))],
            },
            M {
                name: "create_region",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlRegion))],
            },
            M {
                name: "release",
                since: 7,
                ends: true,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "wl_shm_pool",
        version: 3,
        requests: &[
            M {
                name: "create_buffer",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WlBuffer)),
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Uint,
                ],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "resize",
                since: 1,
                ends: false,
                args: &[A::Int],
            },
        ],
        events: &[],
    },
    Description {
        name: "wl_shm",
        version: 3,
        requests: &[
            M {
                name: "create_pool",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlShmPool)), A::Fd, A::Int],
            },
            M {
                name: "release",
                since: 2,
                ends: true,
                args: &[],
            },
        ],
        events: &[M {
            name: "format",
            since: 1,
            ends: false,
            args: &[A::Uint],
        }],
    },
    Description {
        name: "wl_buffer",
        version: 1,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[M {
            name: "release",
            since: 1,
            ends: false,
            args: &[],
        }],
    },
    Description {
        name: "wl_data_offer",
        version: 4,
        requests: &[
            M {
                name: "accept",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Text],
            },
            M {
                name: "receive",
                since: 1,
                ends: false,
                args: &[A::Text, A::Fd],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "finish",
                since: 3,
                ends: false,
                args: &[],
            },
            M {
                name: "set_actions",
                since: 3,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
        ],
        events: &[
            M {
                name: "offer",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "source_actions",
                since: 3,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "action",
                since: 3,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "wl_data_source",
        version: 4,
        requests: &[
            M {
                name: "offer",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_actions",
                since: 3,
                ends: false,
                args: &[A::Uint],
            },
        ],
        events: &[
            M {
                name: "target",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "send",
                since: 1,
                ends: false,
                args: &[A::Text, A::Fd],
            },
            M {
                name: "cancelled",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "dnd_drop_performed",
                since: 3,
                ends: false,
                args: &[],
            },
            M {
                name: "dnd_finished",
                since: 3,
                ends: false,
                args: &[],
            },
            M {
                name: "action",
                since: 3,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "wl_data_device",
        version: 4,
        requests: &[
            M {
                name: "start_drag",
                since: 1,
                ends: false,
                args: &[
                    A::Object(Some(I::WlDataSource)),
                    A::Object(Some(I::WlSurface)),
                    A::Object(Some(I::WlSurface)),
                    A::Uint,
                ],
            },
            M {
                name: "set_selection",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlDataSource)), A::Uint],
            },
            M {
                name: "release",
                since: 2,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "data_offer",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlDataOffer))],
            },
            M {
                name: "enter",
                since: 1,
                ends: false,
                args: &[
                    A::Uint,
                    A::Object(Some(I::WlSurface)),
                    A::Fixed,
                    A::Fixed,
                    A::Object(Some(I::WlDataOffer)),
                ],
            },
            M {
                name: "leave",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "motion",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Fixed, A::Fixed],
            },
            M {
                name: "drop",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "selection",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlDataOffer))],
            },
        ],
    },
    Description {
        name: "wl_data_device_manager",
        version: 4,
        requests: &[
            M {
                name: "create_data_source",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlDataSource))],
            },
            M {
                name: "get_data_device",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlDataDevice)), A::Object(Some(I::WlSeat))],
            },
            M {
                name: "release",
                since: 4,
                ends: true,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "wl_shell",
        version: 1,
        requests: &[M {
            name: "get_shell_surface",
            since: 1,
            ends: false,
            args: &[
                A::New(Some(I::WlShellSurface)),
                A::Object(Some(I::WlSurface)),
            ],
        }],
        events: &[],
    },
    Description {
        name: "wl_shell_surface",
        version: 1,
        requests: &[
            M {
                name: "pong",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "move",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSeat)), A::Uint],
            },
            M {
                name: "resize",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSeat)), A::Uint, A::Uint],
            },
            M {
                name: "set_toplevel",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "set_transient",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSurface)), A::Int, A::Int, A::Uint],
            },
            M {
                name: "set_fullscreen",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Object(Some(I::WlOutput))],
            },
            M {
                name: "set_popup",
                since: 1,
                ends: false,
                args: &[
                    A::Object(Some(I::WlSeat)),
                    A::Uint,
                    A::Object(Some(I::WlSurface)),
                    A::Int,
                    A::Int,
                    A::Uint,
                ],
            },
            M {
                name: "set_maximized",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlOutput))],
            },
            M {
                name: "set_title",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "set_class",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
        ],
        events: &[
            M {
                name: "ping",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "configure",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Int, A::Int],
            },
            M {
                name: "popup_done",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "wl_surface",
        version: 7,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "attach",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlBuffer)), A::Int, A::Int],
            },
            M {
                name: "damage",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Int, A::Int],
            },
            M {
                name: "frame",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlCallback))],
            },
            M {
                name: "set_opaque_region",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlRegion))],
            },
            M {
                name: "set_input_region",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlRegion))],
            },
            M {
                name: "commit",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "set_buffer_transform",
                since: 2,
                ends: false,
                args: &[A::Int],
            },
            M {
                name: "set_buffer_scale",
                since: 3,
                ends: false,
                args: &[A::Int],
            },
            M {
                name: "damage_buffer",
                since: 4,
                ends: false,
                args: &[A::Int, A::Int, A::Int, A::Int],
            },
            M {
                name: "offset",
                since: 5,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "get_release",
                since: 7,
                ends: false,
                args: &[A::New(Some(I::WlCallback))],
            },
        ],
        events: &[
            M {
                name: "enter",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlOutput))],
            },
            M {
                name: "leave",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlOutput))],
            },
            M {
                name: "preferred_buffer_scale",
                since: 6,
                ends: false,
                args: &[A::Int],
            },
            M {
                name: "preferred_buffer_transform",
                since: 6,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "wl_seat",
        version: 11,
        requests: &[
            M {
                name: "get_pointer",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlPointer))],
            },
            M {
                name: "get_keyboard",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlKeyboard))],
            },
            M {
                name: "get_touch",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlTouch))],
            },
            M {
                name: "release",
                since: 5,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "capabilities",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "name",
                since: 2,
                ends: false,
                args: &[A::Text],
            },
        ],
    },
    Description {
        name: "wl_pointer",
        version: 11,
        requests: &[
            M {
                name: "set_cursor",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Object(Some(I::WlSurface)), A::Int, A::Int],
            },
            M {
                name: "release",
                since: 3,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "enter",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Object(Some(I::WlSurface)), A::Fixed, A::Fixed],
            },
            M {
                name: "leave",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Object(Some(I::WlSurface))],
            },
            M {
                name: "motion",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Fixed, A::Fixed],
            },
            M {
                name: "button",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "axis",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Fixed],
            },
            M {
                name: "frame",
                since: 5,
                ends: false,
                args: &[],
            },
            M {
                name: "axis_source",
                since: 5,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "axis_stop",
                since: 5,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "axis_discrete",
                since: 5,
                ends: false,
                args: &[A::Uint, A::Int],
            },
            M {
                name: "axis_value120",
                since: 8,
                ends: false,
                args: &[A::Uint, A::Int],
            },
            M {
                name: "axis_relative_direction",
                since: 9,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "warp",
                since: 11,
                ends: false,
                args: &[A::Fixed, A::Fixed],
            },
        ],
    },
    Description {
        name: "wl_keyboard",
        version: 11,
        requests: &[M {
            name: "release",
            since: 3,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "keymap",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Fd, A::Uint],
            },
            M {
                name: "enter",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Object(Some(I::WlSurface)), A::Array],
            },
            M {
                name: "leave",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Object(Some(I::WlSurface))],
            },
            M {
                name: "key",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "modifiers",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "repeat_info",
                since: 4,
                ends: false,
                args: &[A::Int, A::Int],
            },
        ],
    },
    Description {
        name: "wl_touch",
        version: 11,
        requests: &[M {
            name: "release",
            since: 3,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "down",
                since: 1,
                ends: false,
                args: &[
                    A::Uint,
                    A::Uint,
                    A::Object(Some(I::WlSurface)),
                    A::Int,
                    A::Fixed,
                    A::Fixed,
                ],
            },
            M {
                name: "up",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Int],
            },
            M {
                name: "motion",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Int, A::Fixed, A::Fixed],
            },
            M {
                name: "frame",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "cancel",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "shape",
                since: 6,
                ends: false,
                args: &[A::Int, A::Fixed, A::Fixed],
            },
            M {
                name: "orientation",
                since: 6,
                ends: false,
                args: &[A::Int, A::Fixed],
            },
        ],
    },
    Description {
        name: "wl_output",
        version: 4,
        requests: &[M {
            name: "release",
            since: 3,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "geometry",
                since: 1,
                ends: false,
                args: &[
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Text,
                    A::Text,
                    A::Int,
                ],
            },
            M {
                name: "mode",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Int, A::Int, A::Int],
            },
            M {
                name: "done",
                since: 2,
                ends: false,
                args: &[],
            },
            M {
                name: "scale",
                since: 2,
                ends: false,
                args: &[A::Int],
            },
            M {
                name: "name",
                since: 4,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "description",
                since: 4,
                ends: false,
                args: &[A::Text],
            },
        ],
    },
    Description {
        name: "wl_region",
        version: 7,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "add",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Int, A::Int],
            },
            M {
                name: "subtract",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Int, A::Int],
            },
        ],
        events: &[],
    },
    Description {
        name: "wl_subcompositor",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_subsurface",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WlSubsurface)),
                    A::Object(Some(I::WlSurface)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wl_subsurface",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_position",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "place_above",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSurface))],
            },
            M {
                name: "place_below",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSurface))],
            },
            M {
                name: "set_sync",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "set_desync",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_wm_base",
        version: 7,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "create_positioner",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::XdgPositioner))],
            },
            M {
                name: "get_xdg_surface",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::XdgSurface)), A::Object(Some(I::WlSurface))],
            },
            M {
                name: "pong",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
        events: &[M {
            name: "ping",
            since: 1,
            ends: false,
            args: &[A::Uint],
        }],
    },
    Description {
        name: "xdg_positioner",
        version: 7,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_size",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "set_anchor_rect",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Int, A::Int],
            },
            M {
                name: "set_anchor",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "set_gravity",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "set_constraint_adjustment",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "set_offset",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "set_reactive",
                since: 3,
                ends: false,
                args: &[],
            },
            M {
                name: "set_parent_size",
                since: 3,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "set_parent_configure",
                since: 3,
                ends: false,
                args: &[A::Uint],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_surface",
        version: 7,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_toplevel",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::XdgToplevel))],
            },
            M {
                name: "get_popup",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::XdgPopup)),
                    A::Object(Some(I::XdgSurface)),
                    A::Object(Some(I::XdgPositioner)),
                ],
            },
            M {
                name: "set_window_geometry",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Int, A::Int],
            },
            M {
                name: "ack_configure",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
        events: &[M {
            name: "configure",
            since: 1,
            ends: false,
            args: &[A::Uint],
        }],
    },
    Description {
        name: "xdg_toplevel",
        version: 7,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_parent",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::XdgToplevel))],
            },
            M {
                name: "set_title",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "set_app_id",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "show_window_menu",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSeat)), A::Uint, A::Int, A::Int],
            },
            M {
                name: "move",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSeat)), A::Uint],
            },
            M {
                name: "resize",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSeat)), A::Uint, A::Uint],
            },
            M {
                name: "set_max_size",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "set_min_size",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "set_maximized",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "unset_maximized",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "set_fullscreen",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlOutput))],
            },
            M {
                name: "unset_fullscreen",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "set_minimized",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "configure",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Array],
            },
            M {
                name: "close",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "configure_bounds",
                since: 4,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "wm_capabilities",
                since: 5,
                ends: false,
                args: &[A::Array],
            },
        ],
    },
    Description {
        name: "xdg_popup",
        version: 7,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "grab",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSeat)), A::Uint],
            },
            M {
                name: "reposition",
                since: 3,
                ends: false,
                args: &[A::Object(Some(I::XdgPositioner)), A::Uint],
            },
        ],
        events: &[
            M {
                name: "configure",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Int, A::Int],
            },
            M {
                name: "popup_done",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "repositioned",
                since: 3,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "wp_viewporter",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_viewport",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpViewport)), A::Object(Some(I::WlSurface))],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_viewport",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_source",
                since: 1,
                ends: false,
                args: &[A::Fixed, A::Fixed, A::Fixed, A::Fixed],
            },
            M {
                name: "set_destination",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_presentation",
        version: 3,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "feedback",
                since: 1,
                ends: false,
                args: &[
                    A::Object(Some(I::WlSurface)),
                    A::New(Some(I::WpPresentationFeedback)),
                ],
            },
        ],
        events: &[M {
            name: "clock_id",
            since: 1,
            ends: false,
            args: &[A::Uint],
        }],
    },
    Description {
        name: "wp_presentation_feedback",
        version: 3,
        requests: &[],
        events: &[
            M {
                name: "sync_output",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlOutput))],
            },
            M {
                name: "presented",
                since: 1,
                ends: true,
                args: &[
                    A::Uint,
                    A::Uint,
                    A::Uint,
                    A::Uint,
                    A::Uint,
                    A::Uint,
                    A::Uint,
                ],
            },
            M {
                name: "discarded",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
    },
    Description {
        name: "zwp_linux_dmabuf_v1",
        version: 6,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "create_params",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpLinuxBufferParamsV1))],
            },
            M {
                name: "get_default_feedback",
                since: 4,
                ends: false,
                args: &[A::New(Some(I::ZwpLinuxDmabufFeedbackV1))],
            },
            M {
                name: "get_surface_feedback",
                since: 4,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpLinuxDmabufFeedbackV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[
            M {
                name: "format",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "modifier",
                since: 3,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint],
            },
        ],
    },
    Description {
        name: "zwp_linux_buffer_params_v1",
        version: 6,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "add",
                since: 1,
                ends: false,
                args: &[A::Fd, A::Uint, A::Uint, A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "create",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Uint, A::Uint],
            },
            M {
                name: "create_immed",
                since: 2,
                ends: false,
                args: &[A::New(Some(I::WlBuffer)), A::Int, A::Int, A::Uint, A::Uint],
            },
            M {
                name: "set_sampling_device",
                since: 6,
                ends: false,
                args: &[A::Array],
            },
        ],
        events: &[
            M {
                name: "created",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WlBuffer))],
            },
            M {
                name: "failed",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "zwp_linux_dmabuf_feedback_v1",
        version: 6,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "format_table",
                since: 1,
                ends: false,
                args: &[A::Fd, A::Uint],
            },
            M {
                name: "main_device",
                since: 1,
                ends: false,
                args: &[A::Array],
            },
            M {
                name: "tranche_done",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "tranche_target_device",
                since: 1,
                ends: false,
                args: &[A::Array],
            },
            M {
                name: "tranche_formats",
                since: 1,
                ends: false,
                args: &[A::Array],
            },
            M {
                name: "tranche_flags",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "zwp_tablet_manager_v2",
        version: 2,
        requests: &[
            M {
                name: "get_tablet_seat",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpTabletSeatV2)), A::Object(Some(I::WlSeat))],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "zwp_tablet_seat_v2",
        version: 2,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "tablet_added",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpTabletV2))],
            },
            M {
                name: "tool_added",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpTabletToolV2))],
            },
            M {
                name: "pad_added",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpTabletPadV2))],
            },
        ],
    },
    Description {
        name: "zwp_tablet_tool_v2",
        version: 2,
        requests: &[
            M {
                name: "set_cursor",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Object(Some(I::WlSurface)), A::Int, A::Int],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "type",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "hardware_serial",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "hardware_id_wacom",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "capability",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "removed",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "proximity_in",
                since: 1,
                ends: false,
                args: &[
                    A::Uint,
                    A::Object(Some(I::ZwpTabletV2)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
            M {
                name: "proximity_out",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "down",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "up",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "motion",
                since: 1,
                ends: false,
                args: &[A::Fixed, A::Fixed],
            },
            M {
                name: "pressure",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "distance",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "tilt",
                since: 1,
                ends: false,
                args: &[A::Fixed, A::Fixed],
            },
            M {
                name: "rotation",
                since: 1,
                ends: false,
                args: &[A::Fixed],
            },
            M {
                name: "slider",
                since: 1,
                ends: false,
                args: &[A::Int],
            },
            M {
                name: "wheel",
                since: 1,
                ends: false,
                args: &[A::Fixed, A::Int],
            },
            M {
                name: "button",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "frame",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "zwp_tablet_v2",
        version: 2,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "name",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "id",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "path",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "removed",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "bustype",
                since: 2,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "zwp_tablet_pad_ring_v2",
        version: 2,
        requests: &[
            M {
                name: "set_feedback",
                since: 1,
                ends: false,
                args: &[A::Text, A::Uint],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "source",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "angle",
                since: 1,
                ends: false,
                args: &[A::Fixed],
            },
            M {
                name: "stop",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "frame",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "zwp_tablet_pad_strip_v2",
        version: 2,
        requests: &[
            M {
                name: "set_feedback",
                since: 1,
                ends: false,
                args: &[A::Text, A::Uint],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "source",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "position",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "stop",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "frame",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "zwp_tablet_pad_group_v2",
        version: 2,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "buttons",
                since: 1,
                ends: false,
                args: &[A::Array],
            },
            M {
                name: "ring",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpTabletPadRingV2))],
            },
            M {
                name: "strip",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpTabletPadStripV2))],
            },
            M {
                name: "modes",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "mode_switch",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "dial",
                since: 2,
                ends: false,
                args: &[A::New(Some(I::ZwpTabletPadDialV2))],
            },
        ],
    },
    Description {
        name: "zwp_tablet_pad_v2",
        version: 2,
        requests: &[
            M {
                name: "set_feedback",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Text, A::Uint],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "group",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpTabletPadGroupV2))],
            },
            M {
                name: "path",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "buttons",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "button",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "enter",
                since: 1,
                ends: false,
                args: &[
                    A::Uint,
                    A::Object(Some(I::ZwpTabletV2)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
            M {
                name: "leave",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Object(Some(I::WlSurface))],
            },
            M {
                name: "removed",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "zwp_tablet_pad_dial_v2",
        version: 2,
        requests: &[
            M {
                name: "set_feedback",
                since: 1,
                ends: false,
                args: &[A::Text, A::Uint],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "delta",
                since: 1,
                ends: false,
                args: &[A::Int],
            },
            M {
                name: "frame",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "wp_alpha_modifier_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_surface",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpAlphaModifierSurfaceV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_alpha_modifier_surface_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_multiplier",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_color_manager_v1",
        version: 3,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_output",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpColorManagementOutputV1)),
                    A::Object(Some(I::WlOutput)),
                ],
            },
            M {
                name: "get_surface",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpColorManagementSurfaceV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
            M {
                name: "get_surface_feedback",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpColorManagementSurfaceFeedbackV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
            M {
                name: "create_icc_creator",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpImageDescriptionCreatorIccV1))],
            },
            M {
                name: "create_parametric_creator",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpImageDescriptionCreatorParamsV1))],
            },
            M {
                name: "create_windows_scrgb",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpImageDescriptionV1))],
            },
            M {
                name: "get_image_description",
                since: 2,
                ends: false,
                args: &[
                    A::New(Some(I::WpImageDescriptionV1)),
                    A::Object(Some(I::WpImageDescriptionReferenceV1)),
                ],
            },
            M {
                name: "create_windows_bt2100",
                since: 3,
                ends: false,
                args: &[A::New(Some(I::WpImageDescriptionV1))],
            },
        ],
        events: &[
            M {
                name: "supported_intent",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "supported_feature",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "supported_tf_named",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "supported_primaries_named",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "wp_color_management_output_v1",
        version: 3,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_image_description",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpImageDescriptionV1))],
            },
        ],
        events: &[M {
            name: "image_description_changed",
            since: 1,
            ends: false,
            args: &[],
        }],
    },
    Description {
        name: "wp_color_management_surface_v1",
        version: 3,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_image_description",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WpImageDescriptionV1)), A::Uint],
            },
            M {
                name: "unset_image_description",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_color_management_surface_feedback_v1",
        version: 3,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_preferred",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpImageDescriptionV1))],
            },
            M {
                name: "get_preferred_parametric",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpImageDescriptionV1))],
            },
        ],
        events: &[
            M {
                name: "preferred_changed",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "preferred_changed2",
                since: 2,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
        ],
    },
    Description {
        name: "wp_image_description_creator_icc_v1",
        version: 3,
        requests: &[
            M {
                name: "create",
                since: 1,
                ends: true,
                args: &[A::New(Some(I::WpImageDescriptionV1))],
            },
            M {
                name: "set_icc_file",
                since: 1,
                ends: false,
                args: &[A::Fd, A::Uint, A::Uint],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_image_description_creator_params_v1",
        version: 3,
        requests: &[
            M {
                name: "create",
                since: 1,
                ends: true,
                args: &[A::New(Some(I::WpImageDescriptionV1))],
            },
            M {
                name: "set_tf_named",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "set_tf_power",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "set_primaries_named",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "set_primaries",
                since: 1,
                ends: false,
                args: &[
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                ],
            },
            M {
                name: "set_luminances",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "set_mastering_display_primaries",
                since: 1,
                ends: false,
                args: &[
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                ],
            },
            M {
                name: "set_mastering_luminance",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "set_max_cll",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "set_max_fall",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_image_description_v1",
        version: 3,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_information",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpImageDescriptionInfoV1))],
            },
        ],
        events: &[
            M {
                name: "failed",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Text],
            },
            M {
                name: "ready",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "ready2",
                since: 2,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
        ],
    },
    Description {
        name: "wp_image_description_info_v1",
        version: 3,
        requests: &[],
        events: &[
            M {
                name: "done",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "icc_file",
                since: 1,
                ends: false,
                args: &[A::Fd, A::Uint],
            },
            M {
                name: "primaries",
                since: 1,
                ends: false,
                args: &[
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                ],
            },
            M {
                name: "primaries_named",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "tf_power",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "tf_named",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "luminances",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "target_primaries",
                since: 1,
                ends: false,
                args: &[
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                    A::Int,
                ],
            },
            M {
                name: "target_luminance",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "target_max_cll",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "target_max_fall",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
    },
    Description {
        name: "wp_image_description_reference_v1",
        version: 1,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[],
    },
    Description {
        name: "wp_color_representation_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_surface",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpColorRepresentationSurfaceV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[
            M {
                name: "supported_alpha_mode",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "supported_coefficients_and_ranges",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "wp_color_representation_surface_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_alpha_mode",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "set_coefficients_and_range",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "set_chroma_location",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_commit_timing_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_timer",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpCommitTimerV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_commit_timer_v1",
        version: 1,
        requests: &[
            M {
                name: "set_timestamp",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_content_type_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_surface_content_type",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpContentTypeV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_content_type_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_content_type",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_cursor_shape_manager_v1",
        version: 2,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_pointer",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpCursorShapeDeviceV1)),
                    A::Object(Some(I::WlPointer)),
                ],
            },
            M {
                name: "get_tablet_tool_v2",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpCursorShapeDeviceV1)),
                    A::Object(Some(I::ZwpTabletToolV2)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_cursor_shape_device_v1",
        version: 2,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_shape",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
        ],
        events: &[],
    },
    Description {
        name: "ext_background_effect_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_background_effect",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ExtBackgroundEffectSurfaceV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[M {
            name: "capabilities",
            since: 1,
            ends: false,
            args: &[A::Uint],
        }],
    },
    Description {
        name: "ext_background_effect_surface_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_blur_region",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlRegion))],
            },
        ],
        events: &[],
    },
    Description {
        name: "ext_idle_notifier_v1",
        version: 2,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_idle_notification",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ExtIdleNotificationV1)),
                    A::Uint,
                    A::Object(Some(I::WlSeat)),
                ],
            },
            M {
                name: "get_input_idle_notification",
                since: 2,
                ends: false,
                args: &[
                    A::New(Some(I::ExtIdleNotificationV1)),
                    A::Uint,
                    A::Object(Some(I::WlSeat)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "ext_idle_notification_v1",
        version: 2,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "idled",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "resumed",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "wp_fifo_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_fifo",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpFifoV1)), A::Object(Some(I::WlSurface))],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_fifo_v1",
        version: 1,
        requests: &[
            M {
                name: "set_barrier",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "wait_barrier",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_fractional_scale_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_fractional_scale",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpFractionalScaleV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_fractional_scale_v1",
        version: 1,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[M {
            name: "preferred_scale",
            since: 1,
            ends: false,
            args: &[A::Uint],
        }],
    },
    Description {
        name: "wp_linux_drm_syncobj_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_surface",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpLinuxDrmSyncobjSurfaceV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
            M {
                name: "import_timeline",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::WpLinuxDrmSyncobjTimelineV1)), A::Fd],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_linux_drm_syncobj_timeline_v1",
        version: 1,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[],
    },
    Description {
        name: "wp_linux_drm_syncobj_surface_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_acquire_point",
                since: 1,
                ends: false,
                args: &[
                    A::Object(Some(I::WpLinuxDrmSyncobjTimelineV1)),
                    A::Uint,
                    A::Uint,
                ],
            },
            M {
                name: "set_release_point",
                since: 1,
                ends: false,
                args: &[
                    A::Object(Some(I::WpLinuxDrmSyncobjTimelineV1)),
                    A::Uint,
                    A::Uint,
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_pointer_warp_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "warp_pointer",
                since: 1,
                ends: false,
                args: &[
                    A::Object(Some(I::WlSurface)),
                    A::Object(Some(I::WlPointer)),
                    A::Fixed,
                    A::Fixed,
                    A::Uint,
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_single_pixel_buffer_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "create_u32_rgba_buffer",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WlBuffer)),
                    A::Uint,
                    A::Uint,
                    A::Uint,
                    A::Uint,
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_tearing_control_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_tearing_control",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::WpTearingControlV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "wp_tearing_control_v1",
        version: 1,
        requests: &[
            M {
                name: "set_presentation_hint",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_activation_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_activation_token",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::XdgActivationTokenV1))],
            },
            M {
                name: "activate",
                since: 1,
                ends: false,
                args: &[A::Text, A::Object(Some(I::WlSurface))],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_activation_token_v1",
        version: 1,
        requests: &[
            M {
                name: "set_serial",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Object(Some(I::WlSeat))],
            },
            M {
                name: "set_app_id",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "set_surface",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSurface))],
            },
            M {
                name: "commit",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[M {
            name: "done",
            since: 1,
            ends: false,
            args: &[A::Text],
        }],
    },
    Description {
        name: "xdg_wm_dialog_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_xdg_dialog",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::XdgDialogV1)),
                    A::Object(Some(I::XdgToplevel)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_dialog_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_modal",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "unset_modal",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_system_bell_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "ring",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSurface))],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_toplevel_drag_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_xdg_toplevel_drag",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::XdgToplevelDragV1)),
                    A::Object(Some(I::WlDataSource)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_toplevel_drag_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "attach",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::XdgToplevel)), A::Int, A::Int],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_toplevel_icon_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "create_icon",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::XdgToplevelIconV1))],
            },
            M {
                name: "set_icon",
                since: 1,
                ends: false,
                args: &[
                    A::Object(Some(I::XdgToplevel)),
                    A::Object(Some(I::XdgToplevelIconV1)),
                ],
            },
        ],
        events: &[
            M {
                name: "icon_size",
                since: 1,
                ends: false,
                args: &[A::Int],
            },
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "xdg_toplevel_icon_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_name",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "add_buffer",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlBuffer)), A::Int],
            },
        ],
        events: &[],
    },
    Description {
        name: "xdg_toplevel_tag_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_toplevel_tag",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::XdgToplevel)), A::Text],
            },
            M {
                name: "set_toplevel_description",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::XdgToplevel)), A::Text],
            },
        ],
        events: &[],
    },
    Description {
        name: "zwp_idle_inhibit_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "create_inhibitor",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpIdleInhibitorV1)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "zwp_idle_inhibitor_v1",
        version: 1,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[],
    },
    Description {
        name: "zwp_keyboard_shortcuts_inhibit_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "inhibit_shortcuts",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpKeyboardShortcutsInhibitorV1)),
                    A::Object(Some(I::WlSurface)),
                    A::Object(Some(I::WlSeat)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "zwp_keyboard_shortcuts_inhibitor_v1",
        version: 1,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "active",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "inactive",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "zwp_pointer_constraints_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "lock_pointer",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpLockedPointerV1)),
                    A::Object(Some(I::WlSurface)),
                    A::Object(Some(I::WlPointer)),
                    A::Object(Some(I::WlRegion)),
                    A::Uint,
                ],
            },
            M {
                name: "confine_pointer",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpConfinedPointerV1)),
                    A::Object(Some(I::WlSurface)),
                    A::Object(Some(I::WlPointer)),
                    A::Object(Some(I::WlRegion)),
                    A::Uint,
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "zwp_locked_pointer_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_cursor_position_hint",
                since: 1,
                ends: false,
                args: &[A::Fixed, A::Fixed],
            },
            M {
                name: "set_region",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlRegion))],
            },
        ],
        events: &[
            M {
                name: "locked",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "unlocked",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "zwp_confined_pointer_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_region",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlRegion))],
            },
        ],
        events: &[
            M {
                name: "confined",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "unconfined",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "zwp_pointer_gestures_v1",
        version: 3,
        requests: &[
            M {
                name: "get_swipe_gesture",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpPointerGestureSwipeV1)),
                    A::Object(Some(I::WlPointer)),
                ],
            },
            M {
                name: "get_pinch_gesture",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpPointerGesturePinchV1)),
                    A::Object(Some(I::WlPointer)),
                ],
            },
            M {
                name: "release",
                since: 2,
                ends: true,
                args: &[],
            },
            M {
                name: "get_hold_gesture",
                since: 3,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpPointerGestureHoldV1)),
                    A::Object(Some(I::WlPointer)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "zwp_pointer_gesture_swipe_v1",
        version: 3,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "begin",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Object(Some(I::WlSurface)), A::Uint],
            },
            M {
                name: "update",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Fixed, A::Fixed],
            },
            M {
                name: "end",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Int],
            },
        ],
    },
    Description {
        name: "zwp_pointer_gesture_pinch_v1",
        version: 3,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "begin",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Object(Some(I::WlSurface)), A::Uint],
            },
            M {
                name: "update",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Fixed, A::Fixed, A::Fixed, A::Fixed],
            },
            M {
                name: "end",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Int],
            },
        ],
    },
    Description {
        name: "zwp_pointer_gesture_hold_v1",
        version: 3,
        requests: &[M {
            name: "destroy",
            since: 3,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "begin",
                since: 3,
                ends: false,
                args: &[A::Uint, A::Uint, A::Object(Some(I::WlSurface)), A::Uint],
            },
            M {
                name: "end",
                since: 3,
                ends: false,
                args: &[A::Uint, A::Uint, A::Int],
            },
        ],
    },
    Description {
        name: "zwp_primary_selection_device_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "create_source",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpPrimarySelectionSourceV1))],
            },
            M {
                name: "get_device",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpPrimarySelectionDeviceV1)),
                    A::Object(Some(I::WlSeat)),
                ],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "zwp_primary_selection_device_v1",
        version: 1,
        requests: &[
            M {
                name: "set_selection",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::ZwpPrimarySelectionSourceV1)), A::Uint],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "data_offer",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpPrimarySelectionOfferV1))],
            },
            M {
                name: "selection",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::ZwpPrimarySelectionOfferV1))],
            },
        ],
    },
    Description {
        name: "zwp_primary_selection_offer_v1",
        version: 1,
        requests: &[
            M {
                name: "receive",
                since: 1,
                ends: false,
                args: &[A::Text, A::Fd],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[M {
            name: "offer",
            since: 1,
            ends: false,
            args: &[A::Text],
        }],
    },
    Description {
        name: "zwp_primary_selection_source_v1",
        version: 1,
        requests: &[
            M {
                name: "offer",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "send",
                since: 1,
                ends: false,
                args: &[A::Text, A::Fd],
            },
            M {
                name: "cancelled",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
    },
    Description {
        name: "zwp_relative_pointer_manager_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_relative_pointer",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZwpRelativePointerV1)),
                    A::Object(Some(I::WlPointer)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "zwp_relative_pointer_v1",
        version: 1,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[M {
            name: "relative_motion",
            since: 1,
            ends: false,
            args: &[A::Uint, A::Uint, A::Fixed, A::Fixed, A::Fixed, A::Fixed],
        }],
    },
    Description {
        name: "zwp_text_input_v3",
        version: 2,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "enable",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "disable",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "set_surrounding_text",
                since: 1,
                ends: false,
                args: &[A::Text, A::Int, A::Int],
            },
            M {
                name: "set_text_change_cause",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "set_content_type",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "set_cursor_rectangle",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Int, A::Int],
            },
            M {
                name: "commit",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "set_available_actions",
                since: 2,
                ends: false,
                args: &[A::Array],
            },
            M {
                name: "show_input_panel",
                since: 2,
                ends: false,
                args: &[],
            },
            M {
                name: "hide_input_panel",
                since: 2,
                ends: false,
                args: &[],
            },
        ],
        events: &[
            M {
                name: "enter",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSurface))],
            },
            M {
                name: "leave",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSurface))],
            },
            M {
                name: "preedit_string",
                since: 1,
                ends: false,
                args: &[A::Text, A::Int, A::Int],
            },
            M {
                name: "commit_string",
                since: 1,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "delete_surrounding_text",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "action",
                since: 2,
                ends: false,
                args: &[A::Uint, A::Uint],
            },
            M {
                name: "language",
                since: 2,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "preedit_hint",
                since: 2,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint],
            },
        ],
    },
    Description {
        name: "zwp_text_input_manager_v3",
        version: 2,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_text_input",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZwpTextInputV3)), A::Object(Some(I::WlSeat))],
            },
        ],
        events: &[],
    },
    Description {
        name: "zxdg_decoration_manager_v1",
        version: 2,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_toplevel_decoration",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZxdgToplevelDecorationV1)),
                    A::Object(Some(I::XdgToplevel)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "zxdg_toplevel_decoration_v1",
        version: 2,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_mode",
                since: 1,
                ends: false,
                args: &[A::Uint],
            },
            M {
                name: "unset_mode",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
        events: &[M {
            name: "configure",
            since: 1,
            ends: false,
            args: &[A::Uint],
        }],
    },
    Description {
        name: "zxdg_exporter_v2",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "export_toplevel",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::ZxdgExportedV2)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
        ],
        events: &[],
    },
    Description {
        name: "zxdg_importer_v2",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "import_toplevel",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZxdgImportedV2)), A::Text],
            },
        ],
        events: &[],
    },
    Description {
        name: "zxdg_exported_v2",
        version: 1,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[M {
            name: "handle",
            since: 1,
            ends: false,
            args: &[A::Text],
        }],
    },
    Description {
        name: "zxdg_imported_v2",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_parent_of",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSurface))],
            },
        ],
        events: &[M {
            name: "destroyed",
            since: 1,
            ends: false,
            args: &[],
        }],
    },
    Description {
        name: "zxdg_output_manager_v1",
        version: 3,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_xdg_output",
                since: 1,
                ends: false,
                args: &[A::New(Some(I::ZxdgOutputV1)), A::Object(Some(I::WlOutput))],
            },
        ],
        events: &[],
    },
    Description {
        name: "zxdg_output_v1",
        version: 3,
        requests: &[M {
            name: "destroy",
            since: 1,
            ends: true,
            args: &[],
        }],
        events: &[
            M {
                name: "logical_position",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "logical_size",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int],
            },
            M {
                name: "done",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "name",
                since: 2,
                ends: false,
                args: &[A::Text],
            },
            M {
                name: "description",
                since: 2,
                ends: false,
                args: &[A::Text],
            },
        ],
    },
    Description {
        name: "cosmic_corner_radius_manager_v1",
        version: 2,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "get_corner_radius",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::CosmicCornerRadiusToplevelV1)),
                    A::Object(Some(I::XdgToplevel)),
                ],
            },
            M {
                name: "get_corner_radius_surface",
                since: 2,
                ends: false,
                args: &[
                    A::New(Some(I::CosmicCornerRadiusToplevelV1)),
                    A::Object(Some(I::XdgSurface)),
                ],
            },
            M {
                name: "get_corner_radius_layer",
                since: 2,
                ends: false,
                args: &[A::New(Some(I::CosmicCornerRadiusLayerV1)), A::Object(None)],
            },
        ],
        events: &[],
    },
    Description {
        name: "cosmic_corner_radius_toplevel_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_radius",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "unset_radius",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "cosmic_corner_radius_layer_v1",
        version: 1,
        requests: &[
            M {
                name: "destroy",
                since: 1,
                ends: true,
                args: &[],
            },
            M {
                name: "set_radius",
                since: 1,
                ends: false,
                args: &[A::Uint, A::Uint, A::Uint, A::Uint],
            },
            M {
                name: "unset_radius",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "set_padding",
                since: 1,
                ends: false,
                args: &[A::Int, A::Int, A::Int, A::Int],
            },
            M {
                name: "unset_padding",
                since: 1,
                ends: false,
                args: &[],
            },
        ],
        events: &[],
    },
    Description {
        name: "org_kde_kwin_blur_manager",
        version: 1,
        requests: &[
            M {
                name: "create",
                since: 1,
                ends: false,
                args: &[
                    A::New(Some(I::OrgKdeKwinBlur)),
                    A::Object(Some(I::WlSurface)),
                ],
            },
            M {
                name: "unset",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlSurface))],
            },
        ],
        events: &[],
    },
    Description {
        name: "org_kde_kwin_blur",
        version: 1,
        requests: &[
            M {
                name: "commit",
                since: 1,
                ends: false,
                args: &[],
            },
            M {
                name: "set_region",
                since: 1,
                ends: false,
                args: &[A::Object(Some(I::WlRegion))],
            },
            M {
                name: "release",
                since: 1,
                ends: true,
                args: &[],
            },
        ],
        events: &[],
    },
];

/// What a window says.
#[allow(dead_code, non_upper_case_globals)]
pub mod request {
    pub mod wl_display {
        pub const sync: u16 = 0;
        pub const get_registry: u16 = 1;
    }
    pub mod wl_registry {
        pub const bind: u16 = 0;
    }
    pub mod wl_compositor {
        pub const create_surface: u16 = 0;
        pub const create_region: u16 = 1;
        pub const release: u16 = 2;
    }
    pub mod wl_shm_pool {
        pub const create_buffer: u16 = 0;
        pub const destroy: u16 = 1;
        pub const resize: u16 = 2;
    }
    pub mod wl_shm {
        pub const create_pool: u16 = 0;
        pub const release: u16 = 1;
    }
    pub mod wl_buffer {
        pub const destroy: u16 = 0;
    }
    pub mod wl_data_offer {
        pub const accept: u16 = 0;
        pub const receive: u16 = 1;
        pub const destroy: u16 = 2;
        pub const finish: u16 = 3;
        pub const set_actions: u16 = 4;
    }
    pub mod wl_data_source {
        pub const offer: u16 = 0;
        pub const destroy: u16 = 1;
        pub const set_actions: u16 = 2;
    }
    pub mod wl_data_device {
        pub const start_drag: u16 = 0;
        pub const set_selection: u16 = 1;
        pub const release: u16 = 2;
    }
    pub mod wl_data_device_manager {
        pub const create_data_source: u16 = 0;
        pub const get_data_device: u16 = 1;
        pub const release: u16 = 2;
    }
    pub mod wl_shell {
        pub const get_shell_surface: u16 = 0;
    }
    pub mod wl_shell_surface {
        pub const pong: u16 = 0;
        pub const r#move: u16 = 1;
        pub const resize: u16 = 2;
        pub const set_toplevel: u16 = 3;
        pub const set_transient: u16 = 4;
        pub const set_fullscreen: u16 = 5;
        pub const set_popup: u16 = 6;
        pub const set_maximized: u16 = 7;
        pub const set_title: u16 = 8;
        pub const set_class: u16 = 9;
    }
    pub mod wl_surface {
        pub const destroy: u16 = 0;
        pub const attach: u16 = 1;
        pub const damage: u16 = 2;
        pub const frame: u16 = 3;
        pub const set_opaque_region: u16 = 4;
        pub const set_input_region: u16 = 5;
        pub const commit: u16 = 6;
        pub const set_buffer_transform: u16 = 7;
        pub const set_buffer_scale: u16 = 8;
        pub const damage_buffer: u16 = 9;
        pub const offset: u16 = 10;
        pub const get_release: u16 = 11;
    }
    pub mod wl_seat {
        pub const get_pointer: u16 = 0;
        pub const get_keyboard: u16 = 1;
        pub const get_touch: u16 = 2;
        pub const release: u16 = 3;
    }
    pub mod wl_pointer {
        pub const set_cursor: u16 = 0;
        pub const release: u16 = 1;
    }
    pub mod wl_keyboard {
        pub const release: u16 = 0;
    }
    pub mod wl_touch {
        pub const release: u16 = 0;
    }
    pub mod wl_output {
        pub const release: u16 = 0;
    }
    pub mod wl_region {
        pub const destroy: u16 = 0;
        pub const add: u16 = 1;
        pub const subtract: u16 = 2;
    }
    pub mod wl_subcompositor {
        pub const destroy: u16 = 0;
        pub const get_subsurface: u16 = 1;
    }
    pub mod wl_subsurface {
        pub const destroy: u16 = 0;
        pub const set_position: u16 = 1;
        pub const place_above: u16 = 2;
        pub const place_below: u16 = 3;
        pub const set_sync: u16 = 4;
        pub const set_desync: u16 = 5;
    }
    pub mod xdg_wm_base {
        pub const destroy: u16 = 0;
        pub const create_positioner: u16 = 1;
        pub const get_xdg_surface: u16 = 2;
        pub const pong: u16 = 3;
    }
    pub mod xdg_positioner {
        pub const destroy: u16 = 0;
        pub const set_size: u16 = 1;
        pub const set_anchor_rect: u16 = 2;
        pub const set_anchor: u16 = 3;
        pub const set_gravity: u16 = 4;
        pub const set_constraint_adjustment: u16 = 5;
        pub const set_offset: u16 = 6;
        pub const set_reactive: u16 = 7;
        pub const set_parent_size: u16 = 8;
        pub const set_parent_configure: u16 = 9;
    }
    pub mod xdg_surface {
        pub const destroy: u16 = 0;
        pub const get_toplevel: u16 = 1;
        pub const get_popup: u16 = 2;
        pub const set_window_geometry: u16 = 3;
        pub const ack_configure: u16 = 4;
    }
    pub mod xdg_toplevel {
        pub const destroy: u16 = 0;
        pub const set_parent: u16 = 1;
        pub const set_title: u16 = 2;
        pub const set_app_id: u16 = 3;
        pub const show_window_menu: u16 = 4;
        pub const r#move: u16 = 5;
        pub const resize: u16 = 6;
        pub const set_max_size: u16 = 7;
        pub const set_min_size: u16 = 8;
        pub const set_maximized: u16 = 9;
        pub const unset_maximized: u16 = 10;
        pub const set_fullscreen: u16 = 11;
        pub const unset_fullscreen: u16 = 12;
        pub const set_minimized: u16 = 13;
    }
    pub mod xdg_popup {
        pub const destroy: u16 = 0;
        pub const grab: u16 = 1;
        pub const reposition: u16 = 2;
    }
    pub mod wp_viewporter {
        pub const destroy: u16 = 0;
        pub const get_viewport: u16 = 1;
    }
    pub mod wp_viewport {
        pub const destroy: u16 = 0;
        pub const set_source: u16 = 1;
        pub const set_destination: u16 = 2;
    }
    pub mod wp_presentation {
        pub const destroy: u16 = 0;
        pub const feedback: u16 = 1;
    }
    pub mod zwp_linux_dmabuf_v1 {
        pub const destroy: u16 = 0;
        pub const create_params: u16 = 1;
        pub const get_default_feedback: u16 = 2;
        pub const get_surface_feedback: u16 = 3;
    }
    pub mod zwp_linux_buffer_params_v1 {
        pub const destroy: u16 = 0;
        pub const add: u16 = 1;
        pub const create: u16 = 2;
        pub const create_immed: u16 = 3;
        pub const set_sampling_device: u16 = 4;
    }
    pub mod zwp_linux_dmabuf_feedback_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_tablet_manager_v2 {
        pub const get_tablet_seat: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod zwp_tablet_seat_v2 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_tablet_tool_v2 {
        pub const set_cursor: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod zwp_tablet_v2 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_tablet_pad_ring_v2 {
        pub const set_feedback: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod zwp_tablet_pad_strip_v2 {
        pub const set_feedback: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod zwp_tablet_pad_group_v2 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_tablet_pad_v2 {
        pub const set_feedback: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod zwp_tablet_pad_dial_v2 {
        pub const set_feedback: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod wp_alpha_modifier_v1 {
        pub const destroy: u16 = 0;
        pub const get_surface: u16 = 1;
    }
    pub mod wp_alpha_modifier_surface_v1 {
        pub const destroy: u16 = 0;
        pub const set_multiplier: u16 = 1;
    }
    pub mod wp_color_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_output: u16 = 1;
        pub const get_surface: u16 = 2;
        pub const get_surface_feedback: u16 = 3;
        pub const create_icc_creator: u16 = 4;
        pub const create_parametric_creator: u16 = 5;
        pub const create_windows_scrgb: u16 = 6;
        pub const get_image_description: u16 = 7;
        pub const create_windows_bt2100: u16 = 8;
    }
    pub mod wp_color_management_output_v1 {
        pub const destroy: u16 = 0;
        pub const get_image_description: u16 = 1;
    }
    pub mod wp_color_management_surface_v1 {
        pub const destroy: u16 = 0;
        pub const set_image_description: u16 = 1;
        pub const unset_image_description: u16 = 2;
    }
    pub mod wp_color_management_surface_feedback_v1 {
        pub const destroy: u16 = 0;
        pub const get_preferred: u16 = 1;
        pub const get_preferred_parametric: u16 = 2;
    }
    pub mod wp_image_description_creator_icc_v1 {
        pub const create: u16 = 0;
        pub const set_icc_file: u16 = 1;
    }
    pub mod wp_image_description_creator_params_v1 {
        pub const create: u16 = 0;
        pub const set_tf_named: u16 = 1;
        pub const set_tf_power: u16 = 2;
        pub const set_primaries_named: u16 = 3;
        pub const set_primaries: u16 = 4;
        pub const set_luminances: u16 = 5;
        pub const set_mastering_display_primaries: u16 = 6;
        pub const set_mastering_luminance: u16 = 7;
        pub const set_max_cll: u16 = 8;
        pub const set_max_fall: u16 = 9;
    }
    pub mod wp_image_description_v1 {
        pub const destroy: u16 = 0;
        pub const get_information: u16 = 1;
    }
    pub mod wp_image_description_reference_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod wp_color_representation_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_surface: u16 = 1;
    }
    pub mod wp_color_representation_surface_v1 {
        pub const destroy: u16 = 0;
        pub const set_alpha_mode: u16 = 1;
        pub const set_coefficients_and_range: u16 = 2;
        pub const set_chroma_location: u16 = 3;
    }
    pub mod wp_commit_timing_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_timer: u16 = 1;
    }
    pub mod wp_commit_timer_v1 {
        pub const set_timestamp: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod wp_content_type_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_surface_content_type: u16 = 1;
    }
    pub mod wp_content_type_v1 {
        pub const destroy: u16 = 0;
        pub const set_content_type: u16 = 1;
    }
    pub mod wp_cursor_shape_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_pointer: u16 = 1;
        pub const get_tablet_tool_v2: u16 = 2;
    }
    pub mod wp_cursor_shape_device_v1 {
        pub const destroy: u16 = 0;
        pub const set_shape: u16 = 1;
    }
    pub mod ext_background_effect_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_background_effect: u16 = 1;
    }
    pub mod ext_background_effect_surface_v1 {
        pub const destroy: u16 = 0;
        pub const set_blur_region: u16 = 1;
    }
    pub mod ext_idle_notifier_v1 {
        pub const destroy: u16 = 0;
        pub const get_idle_notification: u16 = 1;
        pub const get_input_idle_notification: u16 = 2;
    }
    pub mod ext_idle_notification_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod wp_fifo_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_fifo: u16 = 1;
    }
    pub mod wp_fifo_v1 {
        pub const set_barrier: u16 = 0;
        pub const wait_barrier: u16 = 1;
        pub const destroy: u16 = 2;
    }
    pub mod wp_fractional_scale_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_fractional_scale: u16 = 1;
    }
    pub mod wp_fractional_scale_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod wp_linux_drm_syncobj_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_surface: u16 = 1;
        pub const import_timeline: u16 = 2;
    }
    pub mod wp_linux_drm_syncobj_timeline_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod wp_linux_drm_syncobj_surface_v1 {
        pub const destroy: u16 = 0;
        pub const set_acquire_point: u16 = 1;
        pub const set_release_point: u16 = 2;
    }
    pub mod wp_pointer_warp_v1 {
        pub const destroy: u16 = 0;
        pub const warp_pointer: u16 = 1;
    }
    pub mod wp_single_pixel_buffer_manager_v1 {
        pub const destroy: u16 = 0;
        pub const create_u32_rgba_buffer: u16 = 1;
    }
    pub mod wp_tearing_control_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_tearing_control: u16 = 1;
    }
    pub mod wp_tearing_control_v1 {
        pub const set_presentation_hint: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod xdg_activation_v1 {
        pub const destroy: u16 = 0;
        pub const get_activation_token: u16 = 1;
        pub const activate: u16 = 2;
    }
    pub mod xdg_activation_token_v1 {
        pub const set_serial: u16 = 0;
        pub const set_app_id: u16 = 1;
        pub const set_surface: u16 = 2;
        pub const commit: u16 = 3;
        pub const destroy: u16 = 4;
    }
    pub mod xdg_wm_dialog_v1 {
        pub const destroy: u16 = 0;
        pub const get_xdg_dialog: u16 = 1;
    }
    pub mod xdg_dialog_v1 {
        pub const destroy: u16 = 0;
        pub const set_modal: u16 = 1;
        pub const unset_modal: u16 = 2;
    }
    pub mod xdg_system_bell_v1 {
        pub const destroy: u16 = 0;
        pub const ring: u16 = 1;
    }
    pub mod xdg_toplevel_drag_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_xdg_toplevel_drag: u16 = 1;
    }
    pub mod xdg_toplevel_drag_v1 {
        pub const destroy: u16 = 0;
        pub const attach: u16 = 1;
    }
    pub mod xdg_toplevel_icon_manager_v1 {
        pub const destroy: u16 = 0;
        pub const create_icon: u16 = 1;
        pub const set_icon: u16 = 2;
    }
    pub mod xdg_toplevel_icon_v1 {
        pub const destroy: u16 = 0;
        pub const set_name: u16 = 1;
        pub const add_buffer: u16 = 2;
    }
    pub mod xdg_toplevel_tag_manager_v1 {
        pub const destroy: u16 = 0;
        pub const set_toplevel_tag: u16 = 1;
        pub const set_toplevel_description: u16 = 2;
    }
    pub mod zwp_idle_inhibit_manager_v1 {
        pub const destroy: u16 = 0;
        pub const create_inhibitor: u16 = 1;
    }
    pub mod zwp_idle_inhibitor_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_keyboard_shortcuts_inhibit_manager_v1 {
        pub const destroy: u16 = 0;
        pub const inhibit_shortcuts: u16 = 1;
    }
    pub mod zwp_keyboard_shortcuts_inhibitor_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_pointer_constraints_v1 {
        pub const destroy: u16 = 0;
        pub const lock_pointer: u16 = 1;
        pub const confine_pointer: u16 = 2;
    }
    pub mod zwp_locked_pointer_v1 {
        pub const destroy: u16 = 0;
        pub const set_cursor_position_hint: u16 = 1;
        pub const set_region: u16 = 2;
    }
    pub mod zwp_confined_pointer_v1 {
        pub const destroy: u16 = 0;
        pub const set_region: u16 = 1;
    }
    pub mod zwp_pointer_gestures_v1 {
        pub const get_swipe_gesture: u16 = 0;
        pub const get_pinch_gesture: u16 = 1;
        pub const release: u16 = 2;
        pub const get_hold_gesture: u16 = 3;
    }
    pub mod zwp_pointer_gesture_swipe_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_pointer_gesture_pinch_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_pointer_gesture_hold_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_primary_selection_device_manager_v1 {
        pub const create_source: u16 = 0;
        pub const get_device: u16 = 1;
        pub const destroy: u16 = 2;
    }
    pub mod zwp_primary_selection_device_v1 {
        pub const set_selection: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod zwp_primary_selection_offer_v1 {
        pub const receive: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod zwp_primary_selection_source_v1 {
        pub const offer: u16 = 0;
        pub const destroy: u16 = 1;
    }
    pub mod zwp_relative_pointer_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_relative_pointer: u16 = 1;
    }
    pub mod zwp_relative_pointer_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod zwp_text_input_v3 {
        pub const destroy: u16 = 0;
        pub const enable: u16 = 1;
        pub const disable: u16 = 2;
        pub const set_surrounding_text: u16 = 3;
        pub const set_text_change_cause: u16 = 4;
        pub const set_content_type: u16 = 5;
        pub const set_cursor_rectangle: u16 = 6;
        pub const commit: u16 = 7;
        pub const set_available_actions: u16 = 8;
        pub const show_input_panel: u16 = 9;
        pub const hide_input_panel: u16 = 10;
    }
    pub mod zwp_text_input_manager_v3 {
        pub const destroy: u16 = 0;
        pub const get_text_input: u16 = 1;
    }
    pub mod zxdg_decoration_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_toplevel_decoration: u16 = 1;
    }
    pub mod zxdg_toplevel_decoration_v1 {
        pub const destroy: u16 = 0;
        pub const set_mode: u16 = 1;
        pub const unset_mode: u16 = 2;
    }
    pub mod zxdg_exporter_v2 {
        pub const destroy: u16 = 0;
        pub const export_toplevel: u16 = 1;
    }
    pub mod zxdg_importer_v2 {
        pub const destroy: u16 = 0;
        pub const import_toplevel: u16 = 1;
    }
    pub mod zxdg_exported_v2 {
        pub const destroy: u16 = 0;
    }
    pub mod zxdg_imported_v2 {
        pub const destroy: u16 = 0;
        pub const set_parent_of: u16 = 1;
    }
    pub mod zxdg_output_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_xdg_output: u16 = 1;
    }
    pub mod zxdg_output_v1 {
        pub const destroy: u16 = 0;
    }
    pub mod cosmic_corner_radius_manager_v1 {
        pub const destroy: u16 = 0;
        pub const get_corner_radius: u16 = 1;
        pub const get_corner_radius_surface: u16 = 2;
        pub const get_corner_radius_layer: u16 = 3;
    }
    pub mod cosmic_corner_radius_toplevel_v1 {
        pub const destroy: u16 = 0;
        pub const set_radius: u16 = 1;
        pub const unset_radius: u16 = 2;
    }
    pub mod cosmic_corner_radius_layer_v1 {
        pub const destroy: u16 = 0;
        pub const set_radius: u16 = 1;
        pub const unset_radius: u16 = 2;
        pub const set_padding: u16 = 3;
        pub const unset_padding: u16 = 4;
    }
    pub mod org_kde_kwin_blur_manager {
        pub const create: u16 = 0;
        pub const unset: u16 = 1;
    }
    pub mod org_kde_kwin_blur {
        pub const commit: u16 = 0;
        pub const set_region: u16 = 1;
        pub const release: u16 = 2;
    }
}

/// What the compositor says.
#[allow(dead_code, non_upper_case_globals)]
pub mod event {
    pub mod wl_display {
        pub const error: u16 = 0;
        pub const delete_id: u16 = 1;
    }
    pub mod wl_registry {
        pub const global: u16 = 0;
        pub const global_remove: u16 = 1;
    }
    pub mod wl_callback {
        pub const done: u16 = 0;
    }
    pub mod wl_shm {
        pub const format: u16 = 0;
    }
    pub mod wl_buffer {
        pub const release: u16 = 0;
    }
    pub mod wl_data_offer {
        pub const offer: u16 = 0;
        pub const source_actions: u16 = 1;
        pub const action: u16 = 2;
    }
    pub mod wl_data_source {
        pub const target: u16 = 0;
        pub const send: u16 = 1;
        pub const cancelled: u16 = 2;
        pub const dnd_drop_performed: u16 = 3;
        pub const dnd_finished: u16 = 4;
        pub const action: u16 = 5;
    }
    pub mod wl_data_device {
        pub const data_offer: u16 = 0;
        pub const enter: u16 = 1;
        pub const leave: u16 = 2;
        pub const motion: u16 = 3;
        pub const drop: u16 = 4;
        pub const selection: u16 = 5;
    }
    pub mod wl_shell_surface {
        pub const ping: u16 = 0;
        pub const configure: u16 = 1;
        pub const popup_done: u16 = 2;
    }
    pub mod wl_surface {
        pub const enter: u16 = 0;
        pub const leave: u16 = 1;
        pub const preferred_buffer_scale: u16 = 2;
        pub const preferred_buffer_transform: u16 = 3;
    }
    pub mod wl_seat {
        pub const capabilities: u16 = 0;
        pub const name: u16 = 1;
    }
    pub mod wl_pointer {
        pub const enter: u16 = 0;
        pub const leave: u16 = 1;
        pub const motion: u16 = 2;
        pub const button: u16 = 3;
        pub const axis: u16 = 4;
        pub const frame: u16 = 5;
        pub const axis_source: u16 = 6;
        pub const axis_stop: u16 = 7;
        pub const axis_discrete: u16 = 8;
        pub const axis_value120: u16 = 9;
        pub const axis_relative_direction: u16 = 10;
        pub const warp: u16 = 11;
    }
    pub mod wl_keyboard {
        pub const keymap: u16 = 0;
        pub const enter: u16 = 1;
        pub const leave: u16 = 2;
        pub const key: u16 = 3;
        pub const modifiers: u16 = 4;
        pub const repeat_info: u16 = 5;
    }
    pub mod wl_touch {
        pub const down: u16 = 0;
        pub const up: u16 = 1;
        pub const motion: u16 = 2;
        pub const frame: u16 = 3;
        pub const cancel: u16 = 4;
        pub const shape: u16 = 5;
        pub const orientation: u16 = 6;
    }
    pub mod wl_output {
        pub const geometry: u16 = 0;
        pub const mode: u16 = 1;
        pub const done: u16 = 2;
        pub const scale: u16 = 3;
        pub const name: u16 = 4;
        pub const description: u16 = 5;
    }
    pub mod xdg_wm_base {
        pub const ping: u16 = 0;
    }
    pub mod xdg_surface {
        pub const configure: u16 = 0;
    }
    pub mod xdg_toplevel {
        pub const configure: u16 = 0;
        pub const close: u16 = 1;
        pub const configure_bounds: u16 = 2;
        pub const wm_capabilities: u16 = 3;
    }
    pub mod xdg_popup {
        pub const configure: u16 = 0;
        pub const popup_done: u16 = 1;
        pub const repositioned: u16 = 2;
    }
    pub mod wp_presentation {
        pub const clock_id: u16 = 0;
    }
    pub mod wp_presentation_feedback {
        pub const sync_output: u16 = 0;
        pub const presented: u16 = 1;
        pub const discarded: u16 = 2;
    }
    pub mod zwp_linux_dmabuf_v1 {
        pub const format: u16 = 0;
        pub const modifier: u16 = 1;
    }
    pub mod zwp_linux_buffer_params_v1 {
        pub const created: u16 = 0;
        pub const failed: u16 = 1;
    }
    pub mod zwp_linux_dmabuf_feedback_v1 {
        pub const done: u16 = 0;
        pub const format_table: u16 = 1;
        pub const main_device: u16 = 2;
        pub const tranche_done: u16 = 3;
        pub const tranche_target_device: u16 = 4;
        pub const tranche_formats: u16 = 5;
        pub const tranche_flags: u16 = 6;
    }
    pub mod zwp_tablet_seat_v2 {
        pub const tablet_added: u16 = 0;
        pub const tool_added: u16 = 1;
        pub const pad_added: u16 = 2;
    }
    pub mod zwp_tablet_tool_v2 {
        pub const r#type: u16 = 0;
        pub const hardware_serial: u16 = 1;
        pub const hardware_id_wacom: u16 = 2;
        pub const capability: u16 = 3;
        pub const done: u16 = 4;
        pub const removed: u16 = 5;
        pub const proximity_in: u16 = 6;
        pub const proximity_out: u16 = 7;
        pub const down: u16 = 8;
        pub const up: u16 = 9;
        pub const motion: u16 = 10;
        pub const pressure: u16 = 11;
        pub const distance: u16 = 12;
        pub const tilt: u16 = 13;
        pub const rotation: u16 = 14;
        pub const slider: u16 = 15;
        pub const wheel: u16 = 16;
        pub const button: u16 = 17;
        pub const frame: u16 = 18;
    }
    pub mod zwp_tablet_v2 {
        pub const name: u16 = 0;
        pub const id: u16 = 1;
        pub const path: u16 = 2;
        pub const done: u16 = 3;
        pub const removed: u16 = 4;
        pub const bustype: u16 = 5;
    }
    pub mod zwp_tablet_pad_ring_v2 {
        pub const source: u16 = 0;
        pub const angle: u16 = 1;
        pub const stop: u16 = 2;
        pub const frame: u16 = 3;
    }
    pub mod zwp_tablet_pad_strip_v2 {
        pub const source: u16 = 0;
        pub const position: u16 = 1;
        pub const stop: u16 = 2;
        pub const frame: u16 = 3;
    }
    pub mod zwp_tablet_pad_group_v2 {
        pub const buttons: u16 = 0;
        pub const ring: u16 = 1;
        pub const strip: u16 = 2;
        pub const modes: u16 = 3;
        pub const done: u16 = 4;
        pub const mode_switch: u16 = 5;
        pub const dial: u16 = 6;
    }
    pub mod zwp_tablet_pad_v2 {
        pub const group: u16 = 0;
        pub const path: u16 = 1;
        pub const buttons: u16 = 2;
        pub const done: u16 = 3;
        pub const button: u16 = 4;
        pub const enter: u16 = 5;
        pub const leave: u16 = 6;
        pub const removed: u16 = 7;
    }
    pub mod zwp_tablet_pad_dial_v2 {
        pub const delta: u16 = 0;
        pub const frame: u16 = 1;
    }
    pub mod wp_color_manager_v1 {
        pub const supported_intent: u16 = 0;
        pub const supported_feature: u16 = 1;
        pub const supported_tf_named: u16 = 2;
        pub const supported_primaries_named: u16 = 3;
        pub const done: u16 = 4;
    }
    pub mod wp_color_management_output_v1 {
        pub const image_description_changed: u16 = 0;
    }
    pub mod wp_color_management_surface_feedback_v1 {
        pub const preferred_changed: u16 = 0;
        pub const preferred_changed2: u16 = 1;
    }
    pub mod wp_image_description_v1 {
        pub const failed: u16 = 0;
        pub const ready: u16 = 1;
        pub const ready2: u16 = 2;
    }
    pub mod wp_image_description_info_v1 {
        pub const done: u16 = 0;
        pub const icc_file: u16 = 1;
        pub const primaries: u16 = 2;
        pub const primaries_named: u16 = 3;
        pub const tf_power: u16 = 4;
        pub const tf_named: u16 = 5;
        pub const luminances: u16 = 6;
        pub const target_primaries: u16 = 7;
        pub const target_luminance: u16 = 8;
        pub const target_max_cll: u16 = 9;
        pub const target_max_fall: u16 = 10;
    }
    pub mod wp_color_representation_manager_v1 {
        pub const supported_alpha_mode: u16 = 0;
        pub const supported_coefficients_and_ranges: u16 = 1;
        pub const done: u16 = 2;
    }
    pub mod ext_background_effect_manager_v1 {
        pub const capabilities: u16 = 0;
    }
    pub mod ext_idle_notification_v1 {
        pub const idled: u16 = 0;
        pub const resumed: u16 = 1;
    }
    pub mod wp_fractional_scale_v1 {
        pub const preferred_scale: u16 = 0;
    }
    pub mod xdg_activation_token_v1 {
        pub const done: u16 = 0;
    }
    pub mod xdg_toplevel_icon_manager_v1 {
        pub const icon_size: u16 = 0;
        pub const done: u16 = 1;
    }
    pub mod zwp_keyboard_shortcuts_inhibitor_v1 {
        pub const active: u16 = 0;
        pub const inactive: u16 = 1;
    }
    pub mod zwp_locked_pointer_v1 {
        pub const locked: u16 = 0;
        pub const unlocked: u16 = 1;
    }
    pub mod zwp_confined_pointer_v1 {
        pub const confined: u16 = 0;
        pub const unconfined: u16 = 1;
    }
    pub mod zwp_pointer_gesture_swipe_v1 {
        pub const begin: u16 = 0;
        pub const update: u16 = 1;
        pub const end: u16 = 2;
    }
    pub mod zwp_pointer_gesture_pinch_v1 {
        pub const begin: u16 = 0;
        pub const update: u16 = 1;
        pub const end: u16 = 2;
    }
    pub mod zwp_pointer_gesture_hold_v1 {
        pub const begin: u16 = 0;
        pub const end: u16 = 1;
    }
    pub mod zwp_primary_selection_device_v1 {
        pub const data_offer: u16 = 0;
        pub const selection: u16 = 1;
    }
    pub mod zwp_primary_selection_offer_v1 {
        pub const offer: u16 = 0;
    }
    pub mod zwp_primary_selection_source_v1 {
        pub const send: u16 = 0;
        pub const cancelled: u16 = 1;
    }
    pub mod zwp_relative_pointer_v1 {
        pub const relative_motion: u16 = 0;
    }
    pub mod zwp_text_input_v3 {
        pub const enter: u16 = 0;
        pub const leave: u16 = 1;
        pub const preedit_string: u16 = 2;
        pub const commit_string: u16 = 3;
        pub const delete_surrounding_text: u16 = 4;
        pub const done: u16 = 5;
        pub const action: u16 = 6;
        pub const language: u16 = 7;
        pub const preedit_hint: u16 = 8;
    }
    pub mod zxdg_toplevel_decoration_v1 {
        pub const configure: u16 = 0;
    }
    pub mod zxdg_exported_v2 {
        pub const handle: u16 = 0;
    }
    pub mod zxdg_imported_v2 {
        pub const destroyed: u16 = 0;
    }
    pub mod zxdg_output_v1 {
        pub const logical_position: u16 = 0;
        pub const logical_size: u16 = 1;
        pub const done: u16 = 2;
        pub const name: u16 = 3;
        pub const description: u16 = 4;
    }
}
